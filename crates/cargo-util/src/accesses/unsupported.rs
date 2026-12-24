use std::process::Command;
use std::sync::mpsc::{Receiver, channel};

use super::{Delegates, Observation, Scope};

/// Dropping the sender reports that observation is unsupported.
pub(super) fn attach(_: &mut Command, _: Scope, _: &Delegates) -> Option<Receiver<Observation>> {
    Some(channel().1)
}
