use std::process::Command;
use std::sync::mpsc::{Receiver, channel};

use super::{Delegates, OriginTracking, Recording, Scope};

/// Dropping the sender reports that observation is unsupported.
pub(super) fn attach(
    _: &mut Command,
    _: Scope,
    _: &Delegates,
    _: Option<OriginTracking>,
    _: bool,
) -> Option<Receiver<Recording>> {
    Some(channel().1)
}
