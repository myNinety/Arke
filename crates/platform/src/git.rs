//! Git overlays for one directory. Keep only the first component of each path.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

pub use crate::svn::Status;
type States = HashMap<String, Status>;

/// None means this directory has no usable local Git worktree.
pub fn status(dir: &Path) -> Option<States> {
    if !dir.is_absolute()
        || arke_core::remote::is_remote(dir)
        || arke_core::fs::is_network_path(dir)
    {
        return None;
    }
    // Linked worktrees and submodules have a .git file instead of a directory.
    let depth = dir.ancestors().position(|p| p.join(".git").exists())?;
    if dir
        .ancestors()
        .take(depth)
        .any(|p| p.file_name().is_some_and(|n| n == ".git"))
    {
        return None;
    }
    let exe = std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|p| p.is_absolute())
        .map(|p| p.join(if cfg!(windows) { "git.exe" } else { "git" }))
        .find(|p| p.is_file())?;
    let git = || {
        let mut cmd = Command::new(&exe);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        cmd.current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["--no-optional-locks", "-c", "core.fsmonitor=false"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped());
        cmd
    };
    // Browsing should never invoke a clean/process command supplied by a repository.
    if git()
        .args([
            "config",
            "--local",
            "--includes",
            "--get-regexp",
            r"^filter\..*\.(clean|process)$",
        ])
        .stdout(Stdio::null())
        .status()
        .ok()?
        .code()
        != Some(1)
    {
        return None;
    }
    let mut states = States::new();
    // ls-files is relative to the displayed folder. Ignored and untracked paths
    // must never acquire a green check just because status didn't mention them.
    records(
        git().args(["ls-files", "--cached", "-z", "--", "."]),
        |path| {
            record(&mut states, path, 0, Status::Normal);
        },
    )?;
    // Porcelain v1 always uses root-relative paths. Disable rename pairing so
    // both sides of a move contribute to their respective folder summaries.
    records(
        git().args([
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=normal",
            "--ignore-submodules=dirty",
            "--",
            ".",
        ]),
        |row| {
            if let Some((xy, path)) = row.split_at_checked(3) {
                record(&mut states, path, depth, classify(&xy[..2]));
            }
        },
    )?;
    Some(states)
}

fn records(cmd: &mut Command, mut visit: impl FnMut(&[u8])) -> Option<()> {
    let mut child = cmd.spawn().ok()?;
    let mut reader = BufReader::new(child.stdout.take()?);
    let mut row = Vec::new();
    let ok = loop {
        row.clear();
        match reader.read_until(0, &mut row) {
            Ok(0) => break true,
            Ok(_) if row.pop() == Some(0) => visit(&row),
            _ => {
                let _ = child.kill();
                break false;
            }
        }
    };
    (child.wait().ok()?.success() && ok).then_some(())
}

fn classify(xy: &[u8]) -> Status {
    match xy {
        b"??" => Status::Unversioned,
        b"DD" | b"AA" | [b'U', _] | [_, b'U'] => Status::Conflict,
        [_, b'D'] | b"D " => Status::Deleted,
        b"A " | b" A" => Status::Added,
        _ => Status::Modified,
    }
}

fn record(states: &mut States, path: &[u8], depth: usize, status: Status) {
    let mut parts = path.split(|&b| b == b'/');
    let Some(name) = parts.nth(depth).and_then(|s| std::str::from_utf8(s).ok()) else {
        return;
    };
    let nested = parts.next().is_some_and(|s| !s.is_empty());
    let state = states.entry(name.to_owned()).or_insert(Status::Normal);
    if status == Status::Conflict {
        *state = status;
    } else if *state != Status::Conflict && status != Status::Normal {
        if !nested {
            *state = status;
        } else if status != Status::Unversioned {
            *state = Status::Modified;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflicts_win_over_other_descendants() {
        let mut states = States::new();
        for xy in [b"AA", b"DD", b"AU", b"UD", b"UA", b"DU", b"UU"] {
            assert_eq!(classify(xy), Status::Conflict);
        }
        record(&mut states, b"root/sub/conflict", 1, classify(b"UU"));
        record(&mut states, b"root/sub/file", 1, classify(b" D"));
        assert_eq!(states["sub"], Status::Conflict);
        assert_eq!(classify(b"AM"), Status::Modified);
        assert_eq!(classify(b"M "), Status::Modified);
        assert_eq!(classify(b"D "), Status::Deleted);
    }

    #[test]
    #[ignore = "requires git in PATH"]
    fn local_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        assert!(status(root).is_none());
        git(&["init", "-q"]);
        let dir = root.join("sub");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(root.join(".gitignore"), "ignored\n").unwrap();
        std::fs::write(dir.join("文 件"), "one").unwrap();
        std::fs::write(root.join("clean"), "one").unwrap();
        git(&["add", "."]);
        let commit = || {
            git(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "--no-gpg-sign",
                "-qm",
                "test",
            ])
        };
        commit();
        assert_eq!(status(root).unwrap()["sub"], Status::Normal);
        std::fs::write(dir.join("文 件"), "changed").unwrap();
        for name in ["added", "ignored", "other"] {
            std::fs::write(dir.join(name), "new").unwrap();
        }
        git(&["add", "sub/added"]);
        let states = status(root).unwrap();
        assert_eq!(states["clean"], Status::Normal);
        assert_eq!(states["sub"], Status::Modified);
        let states = status(&dir).unwrap();
        assert_eq!(states["文 件"], Status::Modified);
        assert_eq!(states["added"], Status::Added);
        assert_eq!(states["other"], Status::Unversioned);
        assert!(!states.contains_key("ignored"));
        git(&["add", "-u"]);
        commit();
        assert_eq!(status(&dir).unwrap()["added"], Status::Normal);
        assert_eq!(status(root).unwrap()["sub"], Status::Normal);
    }
}
