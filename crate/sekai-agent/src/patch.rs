use cap_std::fs::{Dir, OpenOptions};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

const MAX_FILE_BYTES: usize = 64 * 1024;
const MAX_FILES: usize = 8;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Edit {
    path: PathBuf,
    contents: Option<String>,
    #[serde(default)]
    delete: bool,
}

pub(crate) struct Patch(Vec<FileChange>);

struct FileChange {
    path: PathBuf,
    original: Option<String>,
    contents: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct FileOutcome {
    path: PathBuf,
    applied: bool,
    deleted: bool,
    error: Option<String>,
}

impl Patch {
    pub(crate) fn prepare(root: &Dir, edits: Vec<Edit>) -> io::Result<Self> {
        if !(1..=MAX_FILES).contains(&edits.len()) {
            return Err(io::Error::other("a patch must contain 1 to 8 files"));
        }
        let mut paths = HashSet::new();
        let mut changes = Vec::new();
        for edit in edits {
            let path =
                edit.path
                    .components()
                    .try_fold(PathBuf::new(), |mut result, component| {
                        let Component::Normal(name) = component else {
                            return Err(io::Error::other(
                                "expected a workspace-relative file path",
                            ));
                        };
                        let name = name.to_string_lossy();
                        if name.eq_ignore_ascii_case(".git")
                            || (cfg!(windows) && (name.contains(':') || name.ends_with([' ', '.'])))
                        {
                            return Err(io::Error::other("invalid patch path component"));
                        }
                        result.push(component);
                        Ok(result)
                    })?;
            let key = path.to_string_lossy();
            let key = if cfg!(windows) {
                key.to_lowercase()
            } else {
                key.into_owned()
            };
            if path.as_os_str().is_empty() || !paths.insert(key) {
                return Err(io::Error::other("empty or duplicate patch path"));
            }
            if edit.delete == edit.contents.is_some() {
                return Err(io::Error::other("provide contents or set delete: true"));
            }
            if edit
                .contents
                .as_ref()
                .is_some_and(|text| text.len() > MAX_FILE_BYTES || text.contains('\0'))
            {
                return Err(io::Error::other(
                    "replacement must be UTF-8 text up to 64 KiB",
                ));
            }
            let (parent, name) = parent(root, &path)?;
            let original = current(&parent, name)?.map(|(contents, _)| contents);
            if edit.delete && original.is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "file to delete does not exist",
                ));
            }
            changes.push(FileChange {
                path,
                original,
                contents: edit.contents,
            });
        }
        Ok(Self(changes))
    }

    pub(crate) fn diff(&self) -> String {
        let mut diff = String::new();
        for change in &self.0 {
            if change.original == change.contents {
                continue;
            }
            let original = change.original.as_deref().unwrap_or("");
            let replacement = change.contents.as_deref().unwrap_or("");
            let path = change.path.to_string_lossy();
            let old_path = if change.original.is_some() {
                path.as_ref()
            } else {
                "/dev/null"
            };
            let old_count = original.lines().count();
            let new_path = if change.contents.is_some() {
                path.as_ref()
            } else {
                "/dev/null"
            };
            let new_count = replacement.lines().count();
            use std::fmt::Write as _;
            let _ = writeln!(
                diff,
                "--- {old_path}\n+++ {new_path}\n@@ -{},{old_count} +{},{new_count} @@",
                usize::from(old_count > 0),
                usize::from(new_count > 0)
            );
            for (prefix, text) in [('-', original), ('+', replacement)] {
                for line in text.split_inclusive('\n') {
                    diff.push(prefix);
                    diff.push_str(line);
                    if !line.ends_with('\n') {
                        diff.push_str("\n\\ No newline at end of file\n");
                    }
                }
            }
        }
        diff
    }

    pub(crate) fn apply(self, root: &Dir, cancelled: impl Fn() -> bool) -> Vec<FileOutcome> {
        self.0
            .into_iter()
            .map(|change| {
                let result = if cancelled() {
                    Err(io::Error::other("patch application cancelled"))
                } else {
                    apply_file(root, &change)
                };
                FileOutcome {
                    path: change.path,
                    applied: result.is_ok(),
                    deleted: change.contents.is_none() && result.is_ok(),
                    error: result.err().map(|error| error.to_string()),
                }
            })
            .collect()
    }
}

fn parent<'a>(root: &Dir, path: &'a Path) -> io::Result<(Dir, &'a Path)> {
    let mut dir = root.try_clone()?;
    for component in path.parent().unwrap().components() {
        let name = Path::new(component.as_os_str());
        if !dir.symlink_metadata(name)?.is_dir() {
            return Err(io::Error::other("patch parent must be a regular directory"));
        }
        dir = dir.open_dir(name)?;
    }
    Ok((dir, Path::new(path.file_name().unwrap())))
}

fn current(dir: &Dir, name: &Path) -> io::Result<Option<(String, cap_std::fs::Permissions)>> {
    let metadata = match dir.symlink_metadata(name) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        return Err(io::Error::other("patch target must be a regular file"));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = dir.open_with(name, &options)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES as u64 {
        return Err(io::Error::other(
            "patch target must be a regular file up to 64 KiB",
        ));
    }
    let mut bytes = Vec::new();
    file.take((MAX_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_FILE_BYTES || bytes.contains(&0) {
        return Err(io::Error::other(
            "patch target must be UTF-8 text up to 64 KiB",
        ));
    }
    let text = String::from_utf8(bytes).map_err(io::Error::other)?;
    Ok(Some((text, metadata.permissions())))
}

fn apply_file(root: &Dir, change: &FileChange) -> io::Result<()> {
    let (dir, name) = parent(root, &change.path)?;
    let observed = current(&dir, name)?;
    if observed.as_ref().map(|(text, _)| text) != change.original.as_ref() {
        return Err(io::Error::other("file changed after preview"));
    }
    if change.original == change.contents {
        return Ok(());
    }
    let Some(contents) = &change.contents else {
        return dir.remove_file(name);
    };
    let temporary = format!(".sekai-{}.tmp", crate::random_id()?);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = dir.open_with(&temporary, &options)?;
    let write_result = (|| {
        file.write_all(contents.as_bytes())?;
        if let Some((_, permissions)) = observed {
            file.set_permissions(permissions)?;
        }
        file.sync_all()
    })();
    drop(file);
    let result = write_result.and_then(|()| {
        if change.original.is_none() {
            return dir.hard_link(&temporary, &dir, name);
        }
        if current(&dir, name)?.map(|(text, _)| text) != change.original {
            return Err(io::Error::other("file changed after preview"));
        }
        dir.rename(&temporary, &dir, name)
    });
    let _ = dir.remove_file(&temporary);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use cap_std::ambient_authority;

    #[test]
    fn reports_each_file_when_one_preview_becomes_stale() {
        let workspace = tempfile::tempdir().unwrap();
        let root = Dir::open_ambient_dir(workspace.path(), ambient_authority()).unwrap();
        root.write("first.txt", b"old").unwrap();
        root.write("second.txt", b"old").unwrap();
        let prepared = Patch::prepare(
            &root,
            ["first.txt", "second.txt", "third.txt"]
                .into_iter()
                .map(|path| Edit {
                    path: path.into(),
                    contents: Some("new\n".into()),
                    delete: false,
                })
                .collect(),
        )
        .unwrap();
        assert!(
            prepared
                .diff()
                .contains("-old\n\\ No newline at end of file\n+new")
        );
        root.write("second.txt", b"changed").unwrap();
        let outcomes = prepared.apply(&root, || false);
        assert!(outcomes[0].applied);
        assert!(!outcomes[1].applied);
        assert_eq!(
            outcomes[1].error.as_deref(),
            Some("file changed after preview")
        );
        assert!(outcomes[2].applied);
        assert_eq!(root.read("first.txt").unwrap(), b"new\n");
        assert_eq!(root.read("second.txt").unwrap(), b"changed");
        assert_eq!(root.read("third.txt").unwrap(), b"new\n");
    }
}
