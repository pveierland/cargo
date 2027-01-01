//! Compiler messages in a form that another worktree can show again.
//!
//! Cargo keeps the JSON messages of each compilation and replays them while
//! the unit is fresh. A reused result has to bring the same messages along, or
//! its warnings would disappear. They can name files by their location in the
//! producing worktree, so store such a location by its role.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{Recipe, valid_env_name};
use crate::CargoResult;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Diagnostics {
    Silent,
    EmptyUnusedExterns,
    UnusedExterns(Vec<String>),
    Messages(Vec<Message>),
}

/// One line of JSON, split at the locations it mentions.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Message(Vec<Fragment>);

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Fragment {
    Text(String),
    Location(Role),
}

/// The meaning of a directory that has another path in each worktree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Role {
    Build,
    Package,
    ResolvedPackage,
    Workspace,
}

/// The directories of a worktree as they appear inside a JSON string.
pub(super) struct Locations {
    /// Longer paths first, since one directory can contain another.
    known: Vec<(Role, String)>,
    /// Locations that have no role in another worktree.
    foreign: Vec<String>,
}

impl Locations {
    fn new<'a>(
        known: impl IntoIterator<Item = (Role, &'a Path)>,
        foreign: impl IntoIterator<Item = &'a Path>,
    ) -> Option<Self> {
        let mut known = known
            .into_iter()
            .map(|(role, path)| Some((role, escape(path)?)))
            .collect::<Option<Vec<_>>>()?;
        known.sort_by_key(|(_, path)| std::cmp::Reverse(path.len()));
        let foreign = foreign.into_iter().map(escape).collect::<Option<_>>()?;
        Some(Self { known, foreign })
    }

    fn path(&self, role: Role) -> Option<&str> {
        (self.known.iter())
            .find(|(known, _)| *known == role)
            .map(|(_, path)| path.as_str())
    }

    /// Find the first location, and the longest one at that position.
    fn next<'a>(&'a self, text: &str) -> Option<(usize, Role, &'a str)> {
        (self.known.iter())
            .filter_map(|(role, path)| {
                let start = text
                    .match_indices(path.as_str())
                    .map(|(start, _)| start)
                    .find(|start| ends_component(&text[start + path.len()..]))?;
                Some((start, *role, path.as_str()))
            })
            .min_by_key(|(start, _, path)| (*start, std::cmp::Reverse(path.len())))
    }

    fn split(&self, line: &str) -> Option<Message> {
        let mut fragments = Vec::new();
        let mut rest = line;
        while let Some((start, role, path)) = self.next(rest) {
            fragments.push(Fragment::Text(rest[..start].to_owned()));
            fragments.push(Fragment::Location(role));
            rest = &rest[start + path.len()..];
        }
        fragments.push(Fragment::Text(rest.to_owned()));
        let portable = fragments.iter().all(|fragment| match fragment {
            Fragment::Location(_) => true,
            Fragment::Text(text) => (self.known.iter().map(|(_, path)| path))
                .chain(&self.foreign)
                .all(|path| !text.contains(path.as_str())),
        });
        portable.then_some(Message(fragments))
    }

    fn join(&self, message: &Message) -> Option<String> {
        (message.0.iter())
            .map(|fragment| match fragment {
                Fragment::Text(text) => Some(text.as_str()),
                Fragment::Location(role) => self.path(*role),
            })
            .collect()
    }
}

/// Another name can continue behind a path, as in `/work` and `/workspace`.
fn ends_component(rest: &str) -> bool {
    !rest.starts_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn escape(path: &Path) -> Option<String> {
    let quoted = serde_json::to_string(path.to_str()?).ok()?;
    Some(quoted[1..quoted.len() - 1].to_owned())
}

/// Whether Cargo knows how to replay a line. Tools and debug logs of the
/// compiler can write anything else to the same stream.
fn is_replayable(line: &str) -> bool {
    #[derive(Deserialize)]
    struct Tagged {
        #[serde(rename = "$message_type")]
        kind: String,
    }
    serde_json::from_str::<Tagged>(line).is_ok_and(|message| {
        matches!(
            message.kind.as_str(),
            "diagnostic" | "future_incompat" | "unused_extern"
        )
    })
}

/// The contents of a message file, or nothing if the unit had no messages.
fn read_limited(path: &Path, limit: u64) -> io::Result<Option<String>> {
    match fs::metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Ok(meta) if meta.len() <= limit => fs::read_to_string(path).map(Some),
        Ok(_) => Err(io::ErrorKind::FileTooLarge.into()),
        Err(e) => Err(e),
    }
}

/// Bind the exact bytes classified as silent to the local Check receipt.
/// Registry libraries can have unused externs without user-visible diagnostics.
pub(crate) fn silent_build_report(path: &Path) -> Option<String> {
    use std::io::Read as _;

    let (file, len) = crate::shared_storage::open_regular_with_len(path).ok()?;
    if len == 0 || len > Diagnostics::REPORT_LIMIT {
        return None;
    }
    let mut text = String::with_capacity(len as usize);
    if file.take(len + 1).read_to_string(&mut text).ok()? as u64 != len {
        return None;
    }
    Diagnostics::parse_report(&text)?;
    Some(text)
}

impl Diagnostics {
    const PREFIX: &str =
        r#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":"#;
    const REPORT_LIMIT: u64 = 16 * 1024;
    /// A manifest holds all messages of its unit.
    const LIMIT: u64 = 4 << 20;

    /// Read the messages of a unit. Return `None` if another worktree could
    /// not show them.
    pub(super) fn read(path: &Path, locations: &Locations) -> Option<Self> {
        if let Some(report) = Self::read_report(path) {
            return Some(report);
        }
        let text = read_limited(path, Self::LIMIT).ok()??;
        text.lines()
            .map(|line| is_replayable(line).then(|| locations.split(line)).flatten())
            .collect::<Option<_>>()
            .map(Self::Messages)
    }

    /// Read the messages of a unit that shows nothing to the user.
    pub(super) fn read_report(path: &Path) -> Option<Self> {
        let Some(text) = read_limited(path, Self::REPORT_LIMIT).ok()? else {
            return Some(Self::Silent);
        };
        Self::parse_report(&text)
    }

    fn parse_report(text: &str) -> Option<Self> {
        // Refuse additional diagnostics, fields and unexpected lint levels.
        let array = text
            .trim_end()
            .strip_prefix(Self::PREFIX)?
            .strip_suffix('}')?;
        let names: Vec<String> = serde_json::from_str(array).ok()?;
        if names.is_empty() {
            Some(Self::EmptyUnusedExterns)
        } else if names.iter().all(|name| valid_env_name(name)) {
            Some(Self::UnusedExterns(names))
        } else {
            None
        }
    }

    /// The report about dependencies that the unit does not use.
    pub(super) fn report(names: &[String]) -> CargoResult<String> {
        anyhow::ensure!(
            names.iter().all(|name| valid_env_name(name)),
            "invalid extern name"
        );
        let message = format!("{}{}}}", Self::PREFIX, serde_json::to_string(names)?);
        anyhow::ensure!(
            message.len() as u64 <= Self::REPORT_LIMIT,
            "oversized extern report"
        );
        Ok(message)
    }

    /// The lines that the compiler would print in this worktree.
    pub(super) fn lines(&self, locations: &Locations) -> CargoResult<Vec<String>> {
        match self {
            Self::Silent => Ok(Vec::new()),
            Self::EmptyUnusedExterns => Ok(vec![Self::report(&[])?]),
            Self::UnusedExterns(names) => Ok(vec![Self::report(names)?]),
            Self::Messages(messages) => messages
                .iter()
                .map(|message| {
                    locations
                        .join(message)
                        .filter(|line| !line.contains('\n') && is_replayable(line))
                        .ok_or_else(|| anyhow::anyhow!("invalid compiler message"))
                })
                .collect(),
        }
    }
}

impl Recipe {
    /// Return `None` if a JSON message cannot name each location literally.
    pub(super) fn message_locations(&self) -> Option<Locations> {
        let resolved = [&self.build, &self.cwd].map(|path| path.canonicalize().ok());
        Locations::new(
            [
                (Role::Build, self.build.as_path()),
                (Role::Package, &self.package),
                (Role::ResolvedPackage, &self.resolved_package),
                (Role::Workspace, &self.cwd),
            ],
            (resolved.iter().flatten().map(|path| path.as_path()))
                .chain(
                    (self.relocated_workspace && self.workspace != self.cwd)
                        .then_some(self.workspace.as_path()),
                )
                .chain(self.dependencies.mutable_sources())
                .chain(
                    self.dependencies
                        .native
                        .private_names()
                        .map(PathBuf::as_path),
                ),
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn locations(root: &str) -> Locations {
        let path = |name: &str| format!("{root}{name}");
        Locations::new(
            [
                (Role::Workspace, Path::new(root)),
                (Role::Build, Path::new(&path("/target"))),
                (Role::Package, Path::new(&path("/member"))),
            ],
            [Path::new("/elsewhere/dependency")],
        )
        .unwrap()
    }

    fn message(text: &str) -> String {
        let text = serde_json::to_string(text).unwrap();
        format!(r#"{{"$message_type":"diagnostic","rendered":{text}}}"#)
    }

    fn read(text: &str, root: &str) -> Option<Diagnostics> {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), text).unwrap();
        Diagnostics::read(file.path(), &locations(root))
    }

    #[test]
    fn locations_move_with_the_worktree() {
        let text = |root: &str| {
            let first = message(&format!(
                "\u{1b}[0m{root}/member/src/lib.rs:1 {root}/target/a.rs"
            ));
            let second = message(&format!("in `{root}`: \"quoted\""));
            format!("{first}\n{second}\n")
        };
        let stored = read(&text(r#"/first "tree"#), r#"/first "tree"#).unwrap();
        let encoded = serde_json::to_string(&stored).unwrap();
        assert!(!encoded.contains("first"), "{encoded}");
        let decoded: Diagnostics = serde_json::from_str(&encoded).unwrap();
        let lines = decoded.lines(&locations("/other")).unwrap();
        assert_eq!(lines, text("/other").lines().collect::<Vec<_>>());
    }

    #[test]
    fn unknown_locations_stay_local() {
        assert!(read(&message("/work/member"), "/work").is_some());
        for text in ["/workspace/member", "/elsewhere/dependency/src/lib.rs"] {
            assert!(read(&message(text), "/work").is_none(), "{text}");
        }
    }

    #[test]
    fn only_compiler_messages() {
        assert_eq!(read("", "/work"), Some(Diagnostics::Messages(Vec::new())));
        for text in ["a debug log", "{}", r#"{"$message_type":"artifact"}"#] {
            assert!(read(text, "/work").is_none(), "{text}");
        }
    }

    #[test]
    fn silent_report_preserves_exact_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("output");
        let link = dir.path().join("alias");
        let mut text = format!("{}[ \"unused\" ]}}\r\n", Diagnostics::PREFIX);
        text.push_str(&" ".repeat(Diagnostics::REPORT_LIMIT as usize - text.len()));
        fs::write(&path, &text).unwrap();
        assert_eq!(silent_build_report(&path).as_ref(), Some(&text));
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert_eq!(silent_build_report(&link), None);
        text.push(' ');
        fs::write(&path, text).unwrap();
        assert_eq!(silent_build_report(&path), None);
        fs::write(&path, "").unwrap();
        assert_eq!(silent_build_report(&path), None);
    }

    #[test]
    fn unused_extern_reports() {
        let report = |array: &str| format!("{}{array}}}", Diagnostics::PREFIX);
        for names in ["[]", r#"["first","second_2"]"#] {
            let stored = read(&report(names), "/work").unwrap();
            assert!(!matches!(stored, Diagnostics::Messages(_)));
            assert_eq!(stored.lines(&locations("/other")).unwrap(), [report(names)]);
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        for text in [
            report(r#"["/path"]"#),
            report("[]}\n{"),
            report(r#"[],"rendered":"a warning""#),
        ] {
            fs::write(file.path(), text).unwrap();
            assert_eq!(Diagnostics::read_report(file.path()), None);
            assert_eq!(silent_build_report(file.path()), None);
        }
    }
}
