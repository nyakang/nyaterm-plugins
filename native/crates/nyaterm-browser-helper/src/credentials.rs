//! Identity and secret for HTTP authentication challenges, shared by hosts.
//!
//! The secret is zeroized on drop, and the type is deliberately clone-able:
//! the UI thread keeps the live copy while the authentication handler reads a
//! snapshot of it on every challenge.

use zeroize::Zeroize;

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

impl Drop for Credentials {
    fn drop(&mut self) {
        Zeroize::zeroize(&mut self.password);
    }
}

impl Credentials {
    pub fn is_empty(&self) -> bool {
        self.username.is_empty() && self.password.is_empty()
    }
}
