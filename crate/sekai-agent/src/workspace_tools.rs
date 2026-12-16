use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use globset::{GlobBuilder, GlobMatcher};
use regex::Regex;
use sekai_router::agent::{CancelToken, WorkspaceTool};
use sekai_router::json::Json;
use sekai_router::tools::{CODE_INVALID_ARGUMENTS, check_fields};
use sekai_sdk::ToolSpec;
use serde_json::{Value, json};

use crate::plugins::registered_tool;

const MAX_ENTRIES: usize = 25_000;
const MAX_FILE_BYTES: usize = 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 32 * 1024;
const MAX_MATCHES: usize = 200;

pub(crate) struct WorkspaceFiles(pub(crate) Dir);

impl WorkspaceFiles {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        Ok(Self(Dir::open_ambient_dir(path, ambient_authority())?))
    }

    pub(crate) fn tools(self: Arc<Self>) -> Vec<WorkspaceTool> {
        [
            (
                "read",
                "Read a workspace UTF-8 file. Line numbers are 1-based and inclusive.",
                &[("path", "string"), ("start_line", "integer"), ("end_line", "integer")][..],
                &["path"][..],
                Self::read as ToolFn,
            ),
            (
                "glob",
                "Find workspace files by glob, for example **/*.rs.",
                &[("pattern", "string"), ("limit", "integer")],
                &["pattern"],
                Self::glob,
            ),
            (
                "grep",
                "Search workspace UTF-8 files with a Rust regular expression. Optionally restrict file paths using a glob.",
                &[("pattern", "string"), ("glob", "string"), ("limit", "integer")],
                &["pattern"],
                Self::grep,
            ),
        ]
        .into_iter()
        .map(|(name, description, fields, required, call)| {
            let allowed: Vec<_> = fields.iter().map(|(name, _)| *name).collect();
            let properties: serde_json::Map<String, Value> = fields.iter()
                .map(|(name, kind)| ((*name).to_owned(), json!({"type": kind})))
                .collect();
            let spec = ToolSpec {
                id: name.into(),
                description: description.into(),
                input_schema: json!({"type": "object", "properties": properties,
                    "required": required, "additionalProperties": false}),
                side_effects: false,
            };
            let files = self.clone();
            registered_tool(spec.id.clone(), &spec, move |arguments, cancel| {
                let result = Json::parse(arguments)
                    .map_err(|error| ToolError::arguments(error.to_string()))
                    .and_then(|arguments| {
                        check_fields(&arguments, &allowed)
                            .map_err(|error| ToolError::arguments(error.message))?;
                        call(&files, &arguments, cancel)
                    });
                match result {
                    Ok(result) => Json::object(vec![("ok", Json::Bool(true)), ("result", result)]),
                    Err(error) => error.into_json(),
                }
            })
        })
        .collect()
    }

    fn read(&self, args: &Json, _cancel: &CancelToken) -> ToolResult {
        let path = text(args, "path")?;
        let relative = Path::new(path);
        if relative.components().any(|part| match part {
            Component::Normal(name) => cfg!(windows) && name.to_string_lossy().contains(':'),
            _ => true,
        }) {
            return Err(ToolError::arguments("path must be workspace-relative"));
        }
        let start = number(args, "start_line", 1, usize::MAX)?;
        let end = number(args, "end_line", usize::MAX, usize::MAX)?;
        if end < start {
            return Err(ToolError::arguments("end_line precedes start_line"));
        }
        let contents = self.read_text(relative)?;
        let mut lines = Vec::new();
        let mut output_bytes = 0;
        let mut truncated = false;
        for (index, line) in contents.lines().enumerate().skip(start - 1) {
            let line_number = index + 1;
            if line_number > end {
                break;
            }
            if lines.len() == MAX_MATCHES || output_bytes + line.len() > MAX_OUTPUT_BYTES {
                truncated = true;
                break;
            }
            output_bytes += line.len();
            lines.push(numbered_line(line_number, line));
        }
        Ok(Json::object(vec![
            ("path", Json::string(path)),
            ("lines", Json::array(lines)),
            ("truncated", Json::Bool(truncated)),
        ]))
    }

    fn glob(&self, args: &Json, cancel: &CancelToken) -> ToolResult {
        let pattern = glob_matcher(text(args, "pattern")?)?;
        let mut matches = Matches::new(number(args, "limit", 50, MAX_MATCHES)?);
        let incomplete = self.walk(cancel, |path, display| {
            if pattern.is_match(path) {
                return matches.push(Json::string(display), display.len());
            }
            true
        })?;
        Ok(matches.finish(incomplete, 0))
    }

    fn grep(&self, args: &Json, cancel: &CancelToken) -> ToolResult {
        let pattern = Regex::new(text(args, "pattern")?)
            .map_err(|error| ToolError::arguments(error.to_string()))?;
        let filter = args
            .get("glob")
            .map(|_| text(args, "glob").and_then(glob_matcher))
            .transpose()?;
        let mut matches = Matches::new(number(args, "limit", 50, MAX_MATCHES)?);
        let mut skipped = 0;
        let incomplete = self.walk(cancel, |path, display| {
            if filter.as_ref().is_some_and(|glob| !glob.is_match(path)) {
                return true;
            }
            let Ok(contents) = self.read_text(path) else {
                skipped += 1;
                return true;
            };
            for (index, line) in contents.lines().enumerate() {
                if pattern.is_match(line) {
                    let mut result = numbered_line(index + 1, line);
                    result.set("path", Json::string(display));
                    if !matches.push(result, display.len() + line.len()) {
                        return false;
                    }
                }
            }
            true
        })?;
        Ok(matches.finish(incomplete, skipped))
    }

    fn walk(
        &self,
        cancel: &CancelToken,
        mut file: impl FnMut(&Path, &str) -> bool,
    ) -> Result<bool, ToolError> {
        let mut directories = vec![PathBuf::from(".")];
        let mut visited = 0;
        let mut incomplete = false;
        while let Some(directory) = directories.pop() {
            let entries = match self.0.read_dir(&directory) {
                Ok(entries) => entries,
                Err(error) if directory == Path::new(".") => return Err(error.into()),
                Err(_) => {
                    incomplete = true;
                    continue;
                }
            };
            for entry in entries {
                if cancel.is_cancelled() {
                    return Err(ToolError("cancelled", "workspace search cancelled".into()));
                }
                visited += 1;
                if visited > MAX_ENTRIES {
                    return Ok(true);
                }
                let Ok(entry) = entry else {
                    incomplete = true;
                    continue;
                };
                let name = entry.file_name();
                let path = if directory == Path::new(".") {
                    PathBuf::from(&name)
                } else {
                    directory.join(&name)
                };
                let kind = match entry.file_type() {
                    Ok(kind) => kind,
                    Err(_) => {
                        incomplete = true;
                        continue;
                    }
                };
                if kind.is_dir() && name != ".git" {
                    directories.push(path);
                } else if kind.is_file() {
                    let Some(display) = path.to_str() else {
                        incomplete = true;
                        continue;
                    };
                    let display = display.replace(std::path::MAIN_SEPARATOR, "/");
                    if !file(&path, &display) {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(incomplete)
    }

    pub(crate) fn read_text(&self, path: &Path) -> Result<String, ToolError> {
        if !self.0.metadata(path)?.is_file() {
            return Err(ToolError::arguments("path must identify a regular file"));
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            // A path concurrently changed to a FIFO must not block the agent.
            options.custom_flags(libc::O_NONBLOCK);
        }
        let file = self.0.open_with(path, &options)?;
        if !file.metadata()?.is_file() {
            return Err(ToolError::arguments("path must identify a regular file"));
        }
        let mut bytes = Vec::new();
        file.take((MAX_FILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_FILE_BYTES {
            return Err(ToolError(
                "file_too_large",
                "file exceeds the 1 MiB read limit".into(),
            ));
        }
        if bytes.contains(&0) {
            return Err(ToolError("not_text", "file contains NUL bytes".into()));
        }
        String::from_utf8(bytes).map_err(|_| ToolError("not_text", "file is not UTF-8".into()))
    }
}

type ToolResult = Result<Json, ToolError>;
type ToolFn = fn(&WorkspaceFiles, &Json, &CancelToken) -> ToolResult;

pub(crate) struct ToolError(&'static str, String);

impl ToolError {
    fn arguments(message: impl Into<String>) -> Self {
        Self(CODE_INVALID_ARGUMENTS, message.into())
    }

    fn into_json(self) -> Json {
        Json::object(vec![
            ("ok", Json::Bool(false)),
            (
                "error",
                Json::object(vec![
                    ("code", Json::string(self.0)),
                    ("message", Json::string(self.1)),
                ]),
            ),
        ])
    }
}

impl From<io::Error> for ToolError {
    fn from(error: io::Error) -> Self {
        let code = match error.kind() {
            io::ErrorKind::NotFound => "file_not_found",
            io::ErrorKind::PermissionDenied => "access_denied",
            _ => "workspace_io",
        };
        Self(code, error.to_string())
    }
}

fn text<'a>(args: &'a Json, key: &str) -> Result<&'a str, ToolError> {
    args.get(key)
        .and_then(Json::as_str)
        .filter(|text| !text.is_empty() && text.len() <= 4096)
        .ok_or_else(|| {
            ToolError::arguments(format!(
                "{key} must be a nonempty string of at most 4096 bytes"
            ))
        })
}

fn number(args: &Json, key: &str, default: usize, max: usize) -> Result<usize, ToolError> {
    let Some(value) = args.get(key) else {
        return Ok(default);
    };
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|number| (1..=max).contains(number))
        .ok_or_else(|| ToolError::arguments(format!("{key} must be an integer from 1 to {max}")))
}

fn glob_matcher(pattern: &str) -> Result<GlobMatcher, ToolError> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map(|glob| glob.compile_matcher())
        .map_err(|error| ToolError::arguments(error.to_string()))
}

fn numbered_line(number: usize, line: &str) -> Json {
    Json::object(vec![
        ("line", Json::from(number)),
        ("text", Json::string(line)),
    ])
}

struct Matches {
    values: Vec<Json>,
    bytes: usize,
    limit: usize,
}

impl Matches {
    fn new(limit: usize) -> Self {
        Self {
            values: Vec::new(),
            bytes: 0,
            limit,
        }
    }

    fn push(&mut self, value: Json, bytes: usize) -> bool {
        if self.values.len() == self.limit || self.bytes + bytes > MAX_OUTPUT_BYTES {
            return false;
        }
        self.bytes += bytes;
        self.values.push(value);
        true
    }

    fn finish(self, truncated: bool, skipped_files: usize) -> Json {
        Json::object(vec![
            ("matches", Json::array(self.values)),
            ("truncated", Json::Bool(truncated)),
            ("skipped_files", Json::from(skipped_files)),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn rejects_absolute_and_parent_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        fs::create_dir(&root).unwrap();
        let outside = temp.path().join("outside.txt");
        fs::write(&outside, "outside").unwrap();
        let files = WorkspaceFiles::open(&root).unwrap();
        for path in ["../outside.txt", outside.to_str().unwrap()] {
            let args = Json::object(vec![("path", Json::string(path))]);
            assert!(files.read(&args, &CancelToken::new()).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_external_symlink_file_and_directory() {
        link_escape_test(|outside, root| {
            std::os::unix::fs::symlink(outside, root.join("external")).unwrap();
            std::os::unix::fs::symlink(outside.join("outside.txt"), root.join("alias.txt"))
                .unwrap();
        });
    }

    #[cfg(windows)]
    #[test]
    fn refuses_external_junction() {
        link_escape_test(|outside, root| {
            use std::process::Command;
            let junction = root.join("external");
            let result = Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(junction)
                .arg(outside)
                .output()
                .unwrap();
            assert!(result.status.success(), "{:?}", result);
        });
    }

    #[cfg(any(unix, windows))]
    fn link_escape_test(make_links: impl FnOnce(&Path, &Path)) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        let outside = temp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("outside.txt"), "secret").unwrap();
        make_links(&outside, &root);
        let files = WorkspaceFiles::open(&root).unwrap();
        let cancel = CancelToken::new();
        for path in ["external/outside.txt", "alias.txt"] {
            let args = Json::object(vec![("path", Json::string(path))]);
            assert!(files.read(&args, &cancel).is_err());
        }
        let matches = files
            .grep(
                &Json::object(vec![("pattern", Json::string("secret"))]),
                &cancel,
            )
            .ok()
            .unwrap();
        assert!(
            matches
                .get("matches")
                .unwrap()
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}
