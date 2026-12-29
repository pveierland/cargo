//! Admit only rustflags whose inputs are covered by the request digest.

use super::Unit;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LinkerSelection {
    Default,
    Mold,
    Lld,
    Bfd,
}

pub(super) fn classify(unit: &Unit) -> Option<LinkerSelection> {
    // Cargo inserts other arguments between these lists. An option in
    // one list must never consume an operand from the other.
    LinkerSelection::Default
        .parse(unit.profile.rustflags.iter().map(|flag| flag.as_str()))?
        .parse(unit.rustflags.iter().map(String::as_str))
}

/// Compiler queries may use only flags that depend on the arguments
/// themselves. Even a known linker selector is outside this subset.
#[cfg(target_os = "linux")]
pub(super) fn probe_flags(flags: &[String]) -> bool {
    LinkerSelection::Default.parse(flags.iter().map(String::as_str))
        == Some(LinkerSelection::Default)
}

impl LinkerSelection {
    fn parse<'a>(mut self, mut flags: impl Iterator<Item = &'a str>) -> Option<Self> {
        while let Some(flag) = flags.next() {
            let cfg = if flag == "--cfg" {
                Some(flags.next()?)
            } else {
                flag.strip_prefix("--cfg=")
            };
            if let Some(value) = cfg {
                if !valid_cfg(value) {
                    return None;
                }
                continue;
            }
            let option = if flag == "-C" {
                flags.next()?
            } else {
                flag.strip_prefix("-C")?
            };
            if codegen_option(option) {
                continue;
            }
            let selection = match option {
                "link-arg=-fuse-ld=mold" => Self::Mold,
                "link-arg=-fuse-ld=lld" => Self::Lld,
                "link-arg=-fuse-ld=bfd" => Self::Bfd,
                _ => return None,
            };
            // Nested Cargo configurations may repeat the same selector.
            // Never assume a precedence rule for conflicting arguments.
            if self != Self::Default && self != selection {
                return None;
            }
            self = selection;
        }
        Some(self)
    }
}

// The request hashes the original argument sequence, including spelling,
// order and repeated options. Only accept self-contained codegen settings.
// CPU discovery, external profiles, extra outputs and linker/plugin options
// require additional evidence beyond the compiler and argument digests.
fn codegen_option(option: &str) -> bool {
    let Some((key, value)) = option.split_once('=') else {
        return false;
    };
    match key {
        "target-feature" => value.split(',').all(|feature| {
            let Some(name) = feature.strip_prefix(['+', '-']) else {
                return false;
            };
            name.starts_with(|c: char| c.is_ascii_alphanumeric())
                && name != "native"
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        }),
        "opt-level" => matches!(value, "0" | "1" | "2" | "3" | "s" | "z"),
        "codegen-units" => {
            value.bytes().all(|b| b.is_ascii_digit()) && value.parse::<u32>().is_ok_and(|n| n > 0)
        }
        "panic" => matches!(value, "abort" | "unwind"),
        "debug-assertions" | "overflow-checks" | "force-frame-pointers" => {
            matches!(
                value,
                "yes" | "no" | "on" | "off" | "true" | "false" | "y" | "n"
            )
        }
        _ => false,
    }
}

fn valid_cfg(value: &str) -> bool {
    // Accept an identifier or a simple quoted value. Leave escape
    // sequences and other Rust syntax to an uncached invocation.
    let name = if let Some((name, literal)) = value.split_once('=') {
        let Some(text) = literal.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
            return false;
        };
        if text.contains(['"', '\\']) || text.contains(char::is_control) {
            return false;
        }
        name
    } else {
        value
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || unicode_ident::is_xid_start(c))
        && chars.all(unicode_ident::is_xid_continue)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn host_probe_flags_exclude_linkers_and_external_inputs() {
        assert!(probe_flags(&[
            "--cfg=foo".into(),
            "-C".into(),
            "panic=abort".into()
        ]));
        for flag in [
            "-Clink-arg=-fuse-ld=lld",
            "-Ctarget-cpu=native",
            "@flags",
            "-Cprofile-use=file",
            "-Lsearch",
            "--unknown",
        ] {
            assert!(!probe_flags(&["--cfg=foo".into(), flag.into()]), "{flag}");
        }
    }

    #[test]
    fn cfg_arguments() {
        for flags in [
            &[][..],
            &["--cfg", "foo", "--cfg=bar", "--cfg", "foo"],
            &[r#"--cfg=feature="a-b""#, "--cfg", r#"linker="a b""#],
        ] {
            assert_eq!(
                LinkerSelection::Default.parse(flags.iter().copied()),
                Some(LinkerSelection::Default),
                "{flags:?}"
            );
        }
        for flags in [
            &["--cfg"][..],
            &["--cfg="],
            &["--cfg", "@file"],
            &["--cfg", "--cfg=foo"],
            &["--cfg=key=value"],
            &["--cfg=foo,bar"],
            &["--cfg", "foo\n"],
            &["--cfg=foo", "-L", "path"],
            &["--check-cfg=cfg(foo)"],
            &["--remap-path-prefix=a=b"],
        ] {
            assert_eq!(
                LinkerSelection::Default.parse(flags.iter().copied()),
                None,
                "{flags:?}"
            );
        }
    }

    #[test]
    fn self_contained_codegen_options() {
        let default = LinkerSelection::Default;
        for option in [
            "target-feature=-crt-static",
            "target-feature=+sse4.1,-avx2,+sse4.1",
            "opt-level=z",
            "codegen-units=16",
            "panic=abort",
            "debug-assertions=on",
            "overflow-checks=yes",
            "force-frame-pointers=true",
        ] {
            assert_eq!(default.parse(["-C", option].into_iter()), Some(default));
            let joined = format!("-C{option}");
            assert_eq!(default.parse([joined.as_str()].into_iter()), Some(default));
        }
        for option in [
            "target-cpu=native",
            "target-feature=+native",
            "target-feature=+avx,",
            "target-feature=crt-static",
            "target-feature=+",
            "target-feature=+@foo",
            "target-feature=+avx /tmp/file",
            "target-feature=-a=b",
            "lto=thin",
            "linker-plugin-lto=plugin",
            "profile-use=profile",
            "codegen-units=0",
            "opt-level=native",
            "panic=bad",
            "incremental=state",
            "save-temps=yes",
            "split-debuginfo=packed",
            "link-arg=@response",
        ] {
            assert_eq!(default.parse(["-C", option].into_iter()), None, "{option}");
        }
    }

    #[test]
    fn linker_selection() {
        let default = LinkerSelection::Default;
        let check = |name: &str, selection: LinkerSelection| {
            let option = format!("link-arg=-fuse-ld={name}");
            assert_eq!(
                default.parse(["--cfg=a", "-C", option.as_str()].into_iter()),
                Some(selection)
            );
            let joined = format!("-C{option}");
            assert_eq!(
                default.parse([joined.as_str(), "--cfg", "a"].into_iter()),
                Some(selection)
            );
            assert_eq!(
                selection.parse([joined.as_str()].into_iter()),
                Some(selection)
            );
        };
        check("mold", LinkerSelection::Mold);
        check("lld", LinkerSelection::Lld);
        check("bfd", LinkerSelection::Bfd);
        for flags in [
            &["-C"][..],
            &["-C", "link-arg=-fuse-ld=gold"],
            &["-C", "link-arg=-fuse-ld=/bin/ld"],
            &["-Clink-args=-fuse-ld=mold"],
            &["-Clink-arg=-fuse-ld=lld -Lfoo"],
            &["-Clink-arg=@file"],
            &["-Clinker=cc"],
            &["-Clink-arg=-fuse-ld=bfd", "-C", "link-arg=-fuse-ld=mold"],
        ] {
            assert_eq!(default.parse(flags.iter().copied()), None, "{flags:?}");
        }
    }
}
