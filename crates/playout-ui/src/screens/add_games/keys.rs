//! Focus keys of the Add Games cards that more than one file names: the port of AddGames/keys.ts.

/// `accountFocusKey`'s `control`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AccountControl {
    Signin,
    Signout,
}

impl AccountControl {
    pub const fn as_str(self) -> &'static str {
        match self {
            AccountControl::Signin => "signin",
            AccountControl::Signout => "signout",
        }
    }
}

/// Focus key of a store card's Sign in / Sign out button in Add Games (Library Import).
pub fn account_focus_key(source_id: &str, control: AccountControl) -> String {
    format!("addgames:{}:{source_id}", control.as_str())
}
