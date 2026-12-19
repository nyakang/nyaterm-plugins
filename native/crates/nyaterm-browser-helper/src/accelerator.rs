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
//!
//! The owned set comes from the application's resolved keymap. Before a host
//! advertises `ACCELERATOR_POLICY` the built-in set below keeps an older
//! application working unchanged.

use std::sync::{Arc, RwLock};

use nyaterm_native_protocol::browser::Accelerator;

/// The combinations an older application gets without sending a policy.
///
/// `VK_TAB` with and without Shift (next and previous tab) and `VK_W` (close
/// the tab in front of the user) are the shortcuts the first protocol agreed
/// on. Nothing else is taken, so a page keeps its own Ctrl+A and Ctrl+R.
pub fn builtin_accelerators() -> Vec<Accelerator> {
    use nyaterm_native_protocol::browser::modifier::{CTRL, SHIFT};
    vec![
        Accelerator {
            key: 0x09,
            modifiers: CTRL,
        },
        Accelerator {
            key: 0x09,
            modifiers: CTRL | SHIFT,
        },
        Accelerator {
            key: 0x57,
            modifiers: CTRL,
        },
        Accelerator {
            key: 0x57,
            modifiers: CTRL | SHIFT,
        },
    ]
}

/// The application-owned keystrokes, replaceable at runtime.
///
/// Cloned into each native key handler. Both hosts apply commands on their UI
/// thread, so the lock is never contended; it exists to share one value across
/// callbacks, not to serialize concurrent writers.
#[derive(Debug, Clone)]
pub struct AcceleratorPolicy {
    keys: Arc<RwLock<Vec<Accelerator>>>,
}

impl Default for AcceleratorPolicy {
    fn default() -> Self {
        Self::new(builtin_accelerators())
    }
}

impl AcceleratorPolicy {
    pub fn new(keys: Vec<Accelerator>) -> Self {
        Self {
            keys: Arc::new(RwLock::new(keys)),
        }
    }

    /// Replaces the whole set. An empty set hands every combination to the page.
    pub fn replace(&self, keys: Vec<Accelerator>) {
        if let Ok(mut current) = self.keys.write() {
            *current = keys;
        }
    }

    /// Whether the application owns this exact keystroke while a page has focus.
    pub fn owns(&self, key: u32, modifiers: u32) -> bool {
        self.keys
            .read()
            .map(|keys| {
                keys.iter()
                    .any(|entry| entry.key == key && entry.modifiers == modifiers)
            })
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::{AcceleratorPolicy, builtin_accelerators};
    use nyaterm_native_protocol::browser::Accelerator;
    use nyaterm_native_protocol::browser::modifier::{ALT, CTRL, SHIFT};

    #[test]
    fn builtin_set_takes_only_the_original_shortcuts() {
        let policy = AcceleratorPolicy::new(builtin_accelerators());
        assert!(policy.owns(0x09, CTRL));
        assert!(policy.owns(0x09, CTRL | SHIFT));
        assert!(policy.owns(0x57, CTRL));
        assert!(policy.owns(0x57, CTRL | SHIFT));
        assert!(!policy.owns(0x41, CTRL), "Ctrl+A stays with the page");
        assert!(!policy.owns(0x52, CTRL), "Ctrl+R reloads the page");
        assert!(!policy.owns(0x57, CTRL | ALT));
    }

    #[test]
    fn a_replaced_set_follows_the_resolved_keymap() {
        let policy = AcceleratorPolicy::new(builtin_accelerators());
        policy.replace(vec![
            Accelerator {
                key: 0x54,
                modifiers: CTRL | SHIFT,
            },
            Accelerator {
                key: 0x09,
                modifiers: CTRL,
            },
        ]);
        assert!(
            policy.owns(0x54, CTRL | SHIFT),
            "rebound New Session is taken"
        );
        assert!(policy.owns(0x09, CTRL));
        assert!(
            !policy.owns(0x57, CTRL),
            "the old Ctrl+W now belongs to the page"
        );
        // Exact modifier match: an extra modifier passes the key to the page.
        assert!(!policy.owns(0x54, CTRL | SHIFT | ALT));
    }

    #[test]
    fn an_empty_set_hands_everything_to_the_page() {
        let policy = AcceleratorPolicy::new(Vec::new());
        assert!(!policy.owns(0x09, CTRL));
        assert!(!policy.owns(0x57, CTRL));
    }
}
