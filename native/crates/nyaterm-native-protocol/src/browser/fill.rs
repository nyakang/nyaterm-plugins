//! One-shot page login fill.
//!
//! A management console that puts a login *form* on its page is a different
//! problem from one that answers `401`: there is no challenge to answer and no
//! navigation to retry, only two inputs to fill. The application resolves the
//! connection's identity and secret and sends them once with
//! [`BrowserCommand::FillLogin`](super::BrowserCommand::FillLogin); the host runs
//! the script below, reads back a flag string, and drops the script.
//!
//! Three rules shape the script:
//!
//! - **Top frame only.** A cross-origin frame cannot be reached from the top
//!   document, and a same-origin one is not worth the ambiguity of picking a
//!   field the user cannot see.
//! - **Fraudulent values still reach the page.** The secret has to be typed into
//!   the document, exactly as a user would type it, so the page can read it —
//!   that is what a login form is for. What the page must *not* be able to do is
//!   ask for it, which is why nothing here is reachable from page script: the
//!   host runs this once, on the application's command, and nothing listens.
//! - **No submit by default.** A captcha or a second factor is common on exactly
//!   these pages, and an automatic submit turns "credentials filled" into "login
//!   failed" without the user seeing why.
//!
//! The result travels as a compact flag string rather than JSON: the host has no
//! JSON parser of its own, and the payload is three booleans and an error code.

/// Prefix of a successful fill report.
const OK: &str = "ok";
/// Prefix of a fill that could not run.
const ERR: &str = "err";

/// Script that fills the page's login form.
///
/// `__NYA_USERNAME__`, `__NYA_PASSWORD__` and `__NYA_SUBMIT__` are replaced by
/// [`fill_login_script`]; the literals are already quoted for JavaScript.
const FILL_LOGIN_SCRIPT: &str = r#"(function () {
  try {
    if (window.top !== window.self) { return "err|frame_denied"; }
    function visible(el) {
      if (!el || el.disabled || el.readOnly) { return false; }
      if ((el.type || "").toLowerCase() === "hidden") { return false; }
      var style = window.getComputedStyle(el);
      if (!style || style.visibility === "hidden" || style.display === "none") { return false; }
      var box = el.getBoundingClientRect();
      return box.width > 0 && box.height > 0;
    }
    var secrets = Array.prototype.slice.call(document.querySelectorAll("input[type=password]")).filter(visible);
    if (!secrets.length) { return "err|no_login_form"; }
    // A page with several password fields is usually "new password" plus
    // "repeat", so the markup's own hint wins over document order.
    var target = null;
    for (var i = 0; i < secrets.length; i++) {
      if (secrets[i].autocomplete === "current-password") { target = secrets[i]; break; }
    }
    if (!target) { target = secrets[0]; }
    var scope = target.form || document;
    var texts = Array.prototype.slice.call(scope.querySelectorAll("input")).filter(visible).filter(function (el) {
      var type = (el.type || "text").toLowerCase();
      return el !== target && (type === "text" || type === "email" || type === "tel");
    });
    var user = null;
    for (var j = 0; j < texts.length; j++) {
      if (texts[j].autocomplete === "username") { user = texts[j]; break; }
    }
    if (!user) {
      // The identity box is the nearest text input above the password box;
      // among equals, one whose name or id says what it is wins.
      var above = texts.filter(function (el) {
        return (el.compareDocumentPosition(target) & 4) !== 0;
      });
      var named = above.filter(function (el) {
        return /user|account|login|name|email/i.test((el.name || "") + " " + (el.id || ""));
      });
      user = named.length ? named[named.length - 1] : (above.length ? above[above.length - 1] : null);
    }
    function setValue(el, value) {
      // A framework-controlled input ignores a plain assignment: React and Vue
      // read the property setter, and only the prototype setter bypasses their
      // own tracking well enough for the change to register.
      var descriptor = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value");
      if (descriptor && descriptor.set) { descriptor.set.call(el, value); } else { el.value = value; }
      el.dispatchEvent(new Event("input", { bubbles: true }));
      el.dispatchEvent(new Event("change", { bubbles: true }));
    }
    var filledUser = 0;
    if (user) { setValue(user, __NYA_USERNAME__); filledUser = 1; }
    setValue(target, __NYA_PASSWORD__);
    var submitted = 0;
    if (__NYA_SUBMIT__ && target.form && typeof target.form.requestSubmit === "function") {
      target.form.requestSubmit();
      submitted = 1;
    }
    // Leaning on the password box is what lets the user finish with Enter.
    try { target.focus({ preventScroll: false }); } catch (error) { target.focus(); }
    return "ok|" + filledUser + "|1|" + submitted;
  } catch (error) {
    return "err|script_error";
  }
})()"#;

/// Quotes a string as a JavaScript literal.
///
/// Only the escapes that change meaning are emitted; the result is spliced into
/// [`FILL_LOGIN_SCRIPT`] where a page cannot influence it, but a password may
/// still contain a quote or a backslash.
fn js_string(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for ch in text.chars() {
        match ch {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            ch if (ch as u32) < 0x20 => quoted.push(' '),
            ch => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

/// The one-shot script for this identity and secret.
pub fn fill_login_script(username: &str, password: &str, submit: bool) -> String {
    FILL_LOGIN_SCRIPT
        .replace("__NYA_USERNAME__", &js_string(username))
        .replace("__NYA_PASSWORD__", &js_string(password))
        .replace("__NYA_SUBMIT__", if submit { "true" } else { "false" })
}

/// What the host learned from running [`fill_login_script`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FillReport {
    pub filled_username: bool,
    pub filled_password: bool,
    pub submitted: bool,
    /// Why nothing was filled, when nothing was.
    pub error: Option<String>,
}

impl FillReport {
    /// A report for a script that never ran.
    pub fn failed(code: &str) -> Self {
        Self {
            filled_username: false,
            filled_password: false,
            submitted: false,
            error: Some(code.to_string()),
        }
    }

    /// Reads the flag string a host got back from the page.
    ///
    /// WebView2 hands back the JSON encoding of the returned value, so a string
    /// result arrives quoted; the other hosts hand back the string itself. Both
    /// shapes are accepted, and anything unrecognizable is a script error rather
    /// than a silent success.
    pub fn parse(raw: &str) -> Self {
        let text = raw.trim();
        let text = text
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(text);
        let mut parts = text.split('|');
        match parts.next() {
            Some(OK) => {
                let flag = |value: Option<&str>| value == Some("1");
                Self {
                    filled_username: flag(parts.next()),
                    filled_password: flag(parts.next()),
                    submitted: flag(parts.next()),
                    error: None,
                }
            }
            Some(ERR) => Self::failed(
                parts
                    .next()
                    .filter(|code| !code.is_empty())
                    .unwrap_or("script_error"),
            ),
            _ => Self::failed("script_error"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FillReport, fill_login_script};

    #[test]
    fn the_script_carries_quoted_values_and_never_submits_by_default() {
        let script = fill_login_script("ad\"min", "p\\ass\nword", false);
        assert!(script.contains("setValue(user, \"ad\\\"min\")"));
        assert!(script.contains("\"p\\\\ass\\nword\""));
        assert!(script.contains("if (false && target.form"));
        assert!(!script.contains("__NYA_"));
    }

    #[test]
    fn a_quoted_flag_string_parses_like_a_bare_one() {
        let bare = FillReport::parse("ok|1|1|0");
        assert_eq!(
            bare,
            FillReport {
                filled_username: true,
                filled_password: true,
                submitted: false,
                error: None,
            }
        );
        assert_eq!(FillReport::parse("\"ok|1|1|0\""), bare);
        assert_eq!(FillReport::parse("ok|1|1|1").submitted, true);
    }

    #[test]
    fn a_refusal_keeps_its_code_and_unreadable_output_is_a_script_error() {
        assert_eq!(
            FillReport::parse("\"err|no_login_form\"").error.as_deref(),
            Some("no_login_form")
        );
        assert_eq!(
            FillReport::parse("something else").error.as_deref(),
            Some("script_error")
        );
        assert_eq!(FillReport::parse("").error.as_deref(), Some("script_error"));
        assert_eq!(FillReport::failed("timeout").filled_password, false);
    }
}
