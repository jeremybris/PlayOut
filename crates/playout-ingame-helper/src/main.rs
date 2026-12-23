//! `PlayOutIngame64.exe`: PlayOut's in-game overlay helper. Runs beside PlayOut (never inside the game) and answers
//! one command with exactly one JSON line on stdout (PROTOCOL.md, section 1). Port of C++ `ingame-helper/helper/main.cpp`.
//!
//!   probe  --pid <pid>                         what the game is and whether the overlay may be injected
//!   inject --pid <pid> --dll <path> --pipe <name> --token <64 hex> --playout-pid <pid>
//!   watch  --pid <pid>                         waits for the game to end and reports its exit code
//!   peerparty-invite                           asks the PeerParty game last in front to invite everyone on the LAN

#![cfg(windows)]

mod helper;

fn main() -> std::process::ExitCode {
    helper::run()
}
