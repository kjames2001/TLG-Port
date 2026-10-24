//! X keysym -> Windows virtual-key code (for the X11 window's key state).
//!
//! The caller obtains the keysym from `XKeycodeToKeysym(display, keycode,
//! group = 0)` or `XLookupKeysym(&event, index = 0)` - the key's first
//! layout group, the X equivalent of Windows' layout-independent scancode
//! mapping. (A layout the guest does not model just reports the base
//! layout's key, which is what the game's own keyboard model does.)
//!
//! Letters and digits map onto the Windows VK range (A = 0x41, 0 = 0x30).
//! Modifier keys return their left/right specific codes (VK_LSHIFT 0xA0
//! ...); the generic VK_SHIFT/CONTROL/MENU are set by the caller, exactly
//! as the Windows key state does. A keysym with no Windows equivalent
//! (dead keys, `Multi_key`, ...) returns `None`: the caller drops it.

/// Maps an X keysym to a Windows virtual-key code (`None` when the key has
/// no Windows equivalent). Letters (A-Z) and digits (0-9) are mapped over
/// their whole ranges; the named keys below cover the rest.
pub fn vk_from_keysym(keysym: u64) -> Option<u8> {
    use x11_dl::keysym;
    let k = keysym as u32;

    // Letters a-z -> A-Z (0x41..=0x5A): the ranges are contiguous on both
    // sides (XK_a = 0x61, VK_A = 0x41).
    if (0x61..=0x7A).contains(&k) {
        return Some(k.wrapping_sub(0x20) as u8); // a-z
    }
    // Digits 0-9 (XK_0 = 0x30 = VK_0).
    if (0x30..=0x39).contains(&k) {
        return Some(k as u8);
    }

    // Function keys F1-F24 (XK_F1 = 0xFFBE, VK_F1 = 0x70).
    if (0xFFBE..=0xFFD5).contains(&k) {
        return Some(0x70 + (k - 0xFFBE) as u8);
    }

    Some(match k {
        // Editing / navigation.
        keysym::XK_BackSpace => 0x08,
        keysym::XK_Tab => 0x09,
        keysym::XK_Return => 0x0D, // (also numpad enter)
        keysym::XK_space => 0x20,
        keysym::XK_Escape => 0x1B,
        keysym::XK_Pause => 0x13,
        keysym::XK_Print => 0x2C, // Print Screen (VK_SNAPSHOT)
        keysym::XK_Menu => 0x5D, // context-menu key (VK_APPS)
        keysym::XK_Up => 0x26,
        keysym::XK_Down => 0x28,
        keysym::XK_Left => 0x25,
        keysym::XK_Right => 0x27,
        keysym::XK_Home => 0x24,
        keysym::XK_End => 0x23,
        keysym::XK_Prior => 0x21, // Page Up
        keysym::XK_Next => 0x22, // Page Down
        keysym::XK_Insert => 0x2D,
        keysym::XK_Delete => 0x2E,

        // Modifiers (left/right specific; the generic codes are set by the
        // caller, as Windows key state does).
        keysym::XK_Shift_L => 0xA0,
        keysym::XK_Shift_R => 0xA1,
        keysym::XK_Control_L => 0xA2,
        keysym::XK_Control_R => 0xA3,
        keysym::XK_Alt_L => 0xA4,
        keysym::XK_Alt_R => 0xA5,
        keysym::XK_Meta_L => 0xA4, // (Meta is reported as Alt, like Windows AltGr)
        keysym::XK_Meta_R => 0xA5,
        keysym::XK_Super_L => 0x5B, // Windows key (VK_LWIN)
        keysym::XK_Super_R => 0x5C, // (VK_RWIN)
        keysym::XK_Hyper_L => 0x5B,
        keysym::XK_Hyper_R => 0x5C,

        // Locks.
        keysym::XK_Caps_Lock => 0x14, // VK_CAPITAL
        keysym::XK_Num_Lock => 0x90, // VK_NUMLOCK
        keysym::XK_Scroll_Lock => 0x91, // VK_SCROLL

        // Numpad (VK_NUMPAD0 0x60 .. VK_NUMPAD9 0x69).
        keysym::XK_KP_0 => 0x60,
        keysym::XK_KP_1 => 0x61,
        keysym::XK_KP_2 => 0x62,
        keysym::XK_KP_3 => 0x63,
        keysym::XK_KP_4 => 0x64,
        keysym::XK_KP_5 => 0x65,
        keysym::XK_KP_6 => 0x66,
        keysym::XK_KP_7 => 0x67,
        keysym::XK_KP_8 => 0x68,
        keysym::XK_KP_9 => 0x69,
        keysym::XK_KP_Multiply => 0x6A, // VK_MULTIPLY
        keysym::XK_KP_Add => 0x6B, // VK_ADD
        keysym::XK_KP_Separator => 0x6C, // VK_SEPARATOR
        keysym::XK_KP_Subtract => 0x6D, // VK_SUBTRACT
        keysym::XK_KP_Decimal => 0x6E, // VK_DECIMAL
        keysym::XK_KP_Divide => 0x6F, // VK_DIVIDE
        keysym::XK_KP_Enter => 0x0D, // (return, extended on Windows)
        keysym::XK_KP_Equal => 0x0D,
        keysym::XK_KP_Home => 0x24,
        keysym::XK_KP_End => 0x23,
        keysym::XK_KP_Insert => 0x2D,
        keysym::XK_KP_Delete => 0x2E,
        keysym::XK_KP_Page_Up => 0x21,
        keysym::XK_KP_Page_Down => 0x22,

        // OEM punctuation (US layout, as Windows' scancode mapping does).
        keysym::XK_onesuperior => 0xC0,
        keysym::XK_grave => 0xC0, // (VK_OEM_3, ` / ~)
        keysym::XK_asciitilde => 0xC0,
        keysym::XK_semicolon => 0xBA, // (VK_OEM_1)
        keysym::XK_colon => 0xBA,
        keysym::XK_equal => 0xBB, // (VK_OEM_PLUS)
        keysym::XK_plus => 0xBB,
        keysym::XK_comma => 0xBC, // (VK_OEM_COMMA)
        keysym::XK_less => 0xBC,
        keysym::XK_minus => 0xBD, // (VK_OEM_MINUS)
        keysym::XK_underscore => 0xBD,
        keysym::XK_period => 0xBE, // (VK_OEM_PERIOD)
        keysym::XK_greater => 0xBE,
        keysym::XK_slash => 0xBF, // (VK_OEM_2)
        keysym::XK_question => 0xBF,
        keysym::XK_bracketleft => 0xDB, // (VK_OEM_4)
        keysym::XK_braceleft => 0xDB,
        keysym::XK_backslash => 0xDC, // (VK_OEM_5)
        keysym::XK_bar => 0xDC,
        keysym::XK_apostrophe => 0xDE, // (VK_OEM_7)
        keysym::XK_quoteright => 0xDE,
        keysym::XK_bracketright => 0xDD, // (VK_OEM_6)
        keysym::XK_braceright => 0xDD,
        keysym::XK_numbersign => 0xDE, // (#) shift of ' (some layouts)
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::vk_from_keysym;
    use x11_dl::keysym;

    /// A handful of representative keys across every class the map covers.
    #[test]
    fn letters_digits() {
        assert_eq!(vk_from_keysym(keysym::XK_a as u64), Some(0x41)); // A
        assert_eq!(vk_from_keysym(keysym::XK_z as u64), Some(0x5A)); // Z
        assert_eq!(vk_from_keysym(keysym::XK_0 as u64), Some(0x30));
        assert_eq!(vk_from_keysym(keysym::XK_9 as u64), Some(0x39));
    }

    #[test]
    fn function_keys() {
        assert_eq!(vk_from_keysym(keysym::XK_F1 as u64), Some(0x70));
        assert_eq!(vk_from_keysym(keysym::XK_F10 as u64), Some(0x79));
        assert_eq!(vk_from_keysym(keysym::XK_F24 as u64), Some(0x87));
    }

    #[test]
    fn editing_nav() {
        assert_eq!(vk_from_keysym(keysym::XK_BackSpace as u64), Some(0x08));
        assert_eq!(vk_from_keysym(keysym::XK_Tab as u64), Some(0x09));
        assert_eq!(vk_from_keysym(keysym::XK_Return as u64), Some(0x0D));
        assert_eq!(vk_from_keysym(keysym::XK_Escape as u64), Some(0x1B));
        assert_eq!(vk_from_keysym(keysym::XK_space as u64), Some(0x20));
        assert_eq!(vk_from_keysym(keysym::XK_Up as u64), Some(0x26));
        assert_eq!(vk_from_keysym(keysym::XK_Left as u64), Some(0x25));
        assert_eq!(vk_from_keysym(keysym::XK_Home as u64), Some(0x24));
        assert_eq!(vk_from_keysym(keysym::XK_Delete as u64), Some(0x2E));
    }

    #[test]
    fn modifiers() {
        assert_eq!(vk_from_keysym(keysym::XK_Shift_L as u64), Some(0xA0));
        assert_eq!(vk_from_keysym(keysym::XK_Shift_R as u64), Some(0xA1));
        assert_eq!(vk_from_keysym(keysym::XK_Control_L as u64), Some(0xA2));
        assert_eq!(vk_from_keysym(keysym::XK_Alt_L as u64), Some(0xA4));
        assert_eq!(vk_from_keysym(keysym::XK_Alt_R as u64), Some(0xA5));
    }

    #[test]
    fn oem_and_numpad() {
        assert_eq!(vk_from_keysym(keysym::XK_semicolon as u64), Some(0xBA));
        assert_eq!(vk_from_keysym(keysym::XK_comma as u64), Some(0xBC));
        assert_eq!(vk_from_keysym(keysym::XK_period as u64), Some(0xBE));
        assert_eq!(vk_from_keysym(keysym::XK_slash as u64), Some(0xBF));
        assert_eq!(vk_from_keysym(keysym::XK_bracketleft as u64), Some(0xDB));
        assert_eq!(vk_from_keysym(keysym::XK_backslash as u64), Some(0xDC));
        assert_eq!(vk_from_keysym(keysym::XK_apostrophe as u64), Some(0xDE));
        assert_eq!(vk_from_keysym(keysym::XK_bracketright as u64), Some(0xDD));
        assert_eq!(vk_from_keysym(keysym::XK_Print as u64), Some(0x2C));
        assert_eq!(vk_from_keysym(keysym::XK_KP_5 as u64), Some(0x65));
        assert_eq!(vk_from_keysym(keysym::XK_KP_Enter as u64), Some(0x0D));
    }

    #[test]
    fn unmapped() {
        // Dead keys / multi-key have no Windows VK.
        assert_eq!(vk_from_keysym(0x00FE00), None); // (dead grave)
        assert_eq!(vk_from_keysym(0), None);
    }
}
