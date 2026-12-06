//! Shortcut policy, shared by every webview host.
//!
//! The wire protocol reports virtual keys as Windows virtual-key codes, because
//! that is where the protocol was born; every host maps its platform's key
//! events into the same vocabulary so the application needs one matcher.
//!
//! A webview is a window with its own keyboard handling, so a keystroke that
//! reaches it never reaches the application: without forwarding, `Ctrl+Tab`
//! does nothing and `Ctrl+W` closes nothing, and the only way out of a page is
//! the mouse. Only the combinations the application defines are taken —
//! typing, IME and the page's own shortcuts must pass through.

/// Whether the application owns this keystroke while a page has focus.
///
/// A pure function so the decision is testable without a webview. Only `Ctrl`
/// combinations with no `Alt` are taken: `Alt` belongs to menus and to the
/// page, and anything without `Ctrl` is either typing or a page shortcut.
pub fn application_accelerator(key: u32, modifiers: u32) -> bool {
    use nyaterm_native_protocol::browser::modifier;
    if modifiers & modifier::CTRL == 0 || modifiers & modifier::ALT != 0 {
        return false;
    }
    // VK_TAB, VK_W.
    matches!(key, 0x09 | 0x57)
}

#[cfg(test)]
mod tests {
    use super::application_accelerator;
    use nyaterm_native_protocol::browser::modifier::{ALT, CTRL, SHIFT};

    #[test]
    fn only_the_combinations_the_application_defines_are_taken() {
        // VK_TAB with and without shift: next and previous tab.
        assert!(application_accelerator(0x09, CTRL));
        assert!(application_accelerator(0x09, CTRL | SHIFT));
        // VK_W: close the tab the user is looking at.
        assert!(application_accelerator(0x57, CTRL));

        // Everything else has to reach the page: typing, the page's own
        // shortcuts, and Alt combinations that belong to menus.
        assert!(!application_accelerator(0x09, 0));
        assert!(!application_accelerator(0x57, ALT));
        assert!(!application_accelerator(0x57, CTRL | ALT));
        assert!(
            !application_accelerator(0x41, CTRL),
            "Ctrl+A stays with the page"
        );
        assert!(
            !application_accelerator(0x52, CTRL),
            "Ctrl+R reloads nobody's tab"
        );
    }
}
