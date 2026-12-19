//! A small, shared key-name → virtual-key table.
//!
//! The browser protocol speaks Windows virtual-key codes because that was its
//! first vocabulary, and every host already maps native events into it. The
//! application builds its accelerator set from GPUI key names; the Linux host
//! resolves GDK key names. Both call [`vk_for_key_name`] so the two sides agree
//! on one table instead of drifting into separate mappings.
//!
//! Names are matched case-insensitively and GDK aliases are accepted, so the
//! Linux host can pass `Key::name()` straight through.

/// Maps a GPUI or GDK key name to the protocol's virtual-key code.
///
/// Returns `None` for a key with no agreed code; such a key is left to the page
/// rather than guessed, which is the safe direction for typing and IME.
pub fn vk_for_key_name(name: &str) -> Option<u32> {
    let name = name.to_ascii_lowercase();
    match name.as_str() {
        // Single printable characters. GDK uses "equal"/"comma" while GPUI
        // uses the same names, so one arm covers both.
        "a" => Some(0x41),
        "b" => Some(0x42),
        "c" => Some(0x43),
        "d" => Some(0x44),
        "e" => Some(0x45),
        "f" => Some(0x46),
        "g" => Some(0x47),
        "h" => Some(0x48),
        "i" => Some(0x49),
        "j" => Some(0x4A),
        "k" => Some(0x4B),
        "l" => Some(0x4C),
        "m" => Some(0x4D),
        "n" => Some(0x4E),
        "o" => Some(0x4F),
        "p" => Some(0x50),
        "q" => Some(0x51),
        "r" => Some(0x52),
        "s" => Some(0x53),
        "t" => Some(0x54),
        "u" => Some(0x55),
        "v" => Some(0x56),
        "w" => Some(0x57),
        "x" => Some(0x58),
        "y" => Some(0x59),
        "z" => Some(0x5A),
        "0" => Some(0x30),
        "1" => Some(0x31),
        "2" => Some(0x32),
        "3" => Some(0x33),
        "4" => Some(0x34),
        "5" => Some(0x35),
        "6" => Some(0x36),
        "7" => Some(0x37),
        "8" => Some(0x38),
        "9" => Some(0x39),

        // OEM punctuation. GPUI and GDK names are listed together.
        "comma" | "," => Some(0xBC),
        "period" | "." | "dot" => Some(0xBE),
        "slash" | "/" => Some(0xBF),
        "semicolon" | ";" => Some(0xBA),
        "quote" | "'" | "apostrophe" => Some(0xDE),
        "bracketleft" | "[" => Some(0xDB),
        "bracketright" | "]" => Some(0xDD),
        "backslash" | "\\" => Some(0xDC),
        "minus" | "-" => Some(0xBD),
        "equal" | "=" | "plus" => Some(0xBB),
        "backquote" | "`" | "grave" | "quoteleft" => Some(0xC0),

        // Named keys, with GDK aliases where they differ from GPUI.
        "tab" | "iso_left_tab" => Some(0x09),
        "enter" | "return" | "kp_enter" => Some(0x0D),
        "escape" | "esc" => Some(0x1B),
        "space" | "spacebar" => Some(0x20),
        "backspace" => Some(0x08),
        "delete" => Some(0x2E),
        "insert" => Some(0x2D),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" | "prior" => Some(0x21),
        "pagedown" | "next" => Some(0x22),
        "up" => Some(0x26),
        "down" => Some(0x28),
        "left" => Some(0x25),
        "right" => Some(0x27),
        "f1" => Some(0x70),
        "f2" => Some(0x71),
        "f3" => Some(0x72),
        "f4" => Some(0x73),
        "f5" => Some(0x74),
        "f6" => Some(0x75),
        "f7" => Some(0x76),
        "f8" => Some(0x77),
        "f9" => Some(0x78),
        "f10" => Some(0x79),
        "f11" => Some(0x7A),
        "f12" => Some(0x7B),

        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::vk_for_key_name;

    #[test]
    fn gpui_names_map_to_virtual_keys() {
        assert_eq!(vk_for_key_name("w"), Some(0x57));
        assert_eq!(vk_for_key_name("tab"), Some(0x09));
        assert_eq!(vk_for_key_name("f11"), Some(0x7A));
        assert_eq!(vk_for_key_name("insert"), Some(0x2D));
        assert_eq!(vk_for_key_name("comma"), Some(0xBC));
        assert_eq!(vk_for_key_name("1"), Some(0x31));
    }

    #[test]
    fn gdk_aliases_and_case_are_accepted() {
        assert_eq!(vk_for_key_name("W"), Some(0x57));
        assert_eq!(vk_for_key_name("Return"), Some(0x0D), "GDK Enter alias");
        assert_eq!(vk_for_key_name("ISO_Left_Tab"), Some(0x09));
        assert_eq!(vk_for_key_name("grave"), Some(0xC0));
        assert_eq!(vk_for_key_name("Left"), Some(0x25));
    }

    #[test]
    fn printable_punctuation_matches_named_keys() {
        for (key, name) in [
            (",", "comma"),
            ("=", "equal"),
            ("-", "minus"),
            ("`", "grave"),
            ("plus", "equal"),
        ] {
            assert_eq!(vk_for_key_name(key), vk_for_key_name(name));
        }
    }

    #[test]
    fn unknown_keys_are_left_to_the_page() {
        assert_eq!(vk_for_key_name(""), None);
        assert_eq!(vk_for_key_name("fn"), None);
        assert_eq!(vk_for_key_name("dead"), None);
    }
}
