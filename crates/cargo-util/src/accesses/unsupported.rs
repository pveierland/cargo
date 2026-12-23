use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{Receiver, channel};

use super::{Observation, Scope};

/// Dropping the sender reports that observation is unsupported.
pub(super) fn attach(_: &mut Command, _: Scope, _: &[PathBuf]) -> Option<Receiver<Observation>> {
    Some(channel().1)
}
