use std::fmt::Display;
use std::sync::LazyLock;

use regex::Regex;

/// An API error's own message, without Electron's "Error invoking remote method '…': Error: " prefix.
///
/// PORT-NOTE: no IPC bridge adds that prefix here, but a paired PC may still run the Electron version and send a
/// message that has it.
pub fn ipc_error_message(err: &(impl Display + ?Sized)) -> String {
    static PREFIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^Error invoking remote method '[^']*': (?:Error: )?").expect("static regex")
    });
    PREFIX.replace(&err.to_string(), "").into_owned()
}
