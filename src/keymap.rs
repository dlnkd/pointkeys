//! The live system keymap: key labels, character -> key lookups for uinput,
//! and dead-key composition. Port of the Python fork's system_keymap.py.

use std::collections::HashMap;
use std::ffi::OsString;

use xkbcommon::xkb::{self, Keycode, Keysym, compose};

const XKB_OFFSET: u32 = 8;
/// Keys uinput declares (KEY_ESC .. KEY_MICMUTE).
pub const MAX_EVDEV_CODE: u16 = 248;
const KEY_LEFTSHIFT: u16 = 42;
const KEY_RIGHTALT: u16 = 100;

/// Spacing characters that dead-key layouts only offer as "dead key, then Space".
const DEAD_FOR_SPACING: &[(char, &str)] =
    &[('^', "dead_circumflex"), ('`', "dead_grave"), ('~', "dead_tilde"), ('\'', "dead_acute"), ('"', "dead_diaeresis")];

/// Combining marks and the dead key that produces them.
const DEAD_FOR_MARK: &[(char, &str)] = &[
    ('\u{300}', "dead_grave"),
    ('\u{301}', "dead_acute"),
    ('\u{302}', "dead_circumflex"),
    ('\u{303}', "dead_tilde"),
    ('\u{304}', "dead_macron"),
    ('\u{306}', "dead_breve"),
    ('\u{307}', "dead_abovedot"),
    ('\u{308}', "dead_diaeresis"),
    ('\u{30a}', "dead_abovering"),
    ('\u{30b}', "dead_doubleacute"),
    ('\u{30c}', "dead_caron"),
    ('\u{327}', "dead_cedilla"),
    ('\u{328}', "dead_ogonek"),
];

/// Labels for dead keys, which have no character of their own.
const DEAD_LABELS: &[(&str, &str)] = &[
    ("dead_grave", "`"),
    ("dead_acute", "´"),
    ("dead_circumflex", "^"),
    ("dead_tilde", "~"),
    ("dead_macron", "¯"),
    ("dead_breve", "˘"),
    ("dead_abovedot", "˙"),
    ("dead_diaeresis", "¨"),
    ("dead_abovering", "°"),
    ("dead_doubleacute", "˝"),
    ("dead_caron", "ˇ"),
    ("dead_cedilla", "¸"),
    ("dead_ogonek", "˛"),
    ("dead_belowdot", "\u{323}"),
    ("dead_belowmacron", "\u{331}"),
    ("dead_hook", "\u{309}"),
    ("dead_horn", "\u{31b}"),
    ("dead_stroke", "/"),
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KeyStroke {
    pub code: u16,
    pub shift: bool,
    pub level3: bool,
}

/// What a character key does when pressed, after dead-key composition.
pub enum Typed {
    /// Text to insert.
    Text(String),
    /// A dead key or compose sequence is in progress.
    Pending,
    /// Nothing (e.g. the sequence was cancelled, or the key has no symbol).
    Nothing,
}

pub struct SystemKeymap {
    keymap: xkb::Keymap,
    state: xkb::State,
    compose: Option<compose::State>,
    /// Active layout (XKB group).
    pub group: u32,
    shift_mask: u32,
    lock_mask: u32,
    level3_mask: u32,
    by_sym: HashMap<u32, Vec<(u32, u32)>>, // keysym -> (xkb keycode, level)
    level3_code: Option<u16>,
    common_codes: Vec<u16>,
}

impl SystemKeymap {
    /// Parse a keymap string (as sent on wl_keyboard).
    pub fn from_string(text: String, common_codes: Vec<u16>) -> Option<Self> {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_string(&ctx, text, xkb::KEYMAP_FORMAT_TEXT_V1, xkb::KEYMAP_COMPILE_NO_FLAGS)?;
        let compose = compose_table(&ctx).map(|table| compose::State::new(&table, compose::STATE_NO_FLAGS));
        let state = xkb::State::new(&keymap);
        let mask = |name: &str| {
            let index = keymap.mod_get_index(name);
            if index == xkb::MOD_INVALID { 0 } else { 1 << index }
        };
        let (shift_mask, lock_mask, level3_mask) = (mask("Shift"), mask("Lock"), mask("Mod5"));

        let mut by_sym: HashMap<u32, Vec<(u32, u32)>> = HashMap::new();
        keymap.key_for_each(|km, keycode| {
            for layout in 0..km.num_layouts_for_key(keycode) {
                for level in 0..km.num_levels_for_key(keycode, layout) {
                    for sym in km.key_get_syms_by_level(keycode, layout, level) {
                        by_sym.entry(sym.raw()).or_default().push((keycode.raw(), level));
                    }
                }
            }
        });

        let mut keymap =
            SystemKeymap { keymap, state, compose, group: 0, shift_mask, lock_mask, level3_mask, by_sym, level3_code: None, common_codes };
        keymap.refresh_level3();
        Some(keymap)
    }

    pub fn layout_count(&self) -> u32 {
        self.keymap.num_layouts()
    }

    pub fn layout_name(&self) -> String {
        self.keymap.layout_get_name(self.group).to_string()
    }

    pub fn set_group(&mut self, group: u32) {
        self.group = if group < self.layout_count() { group } else { 0 };
        self.refresh_level3();
        self.reset_compose();
    }

    fn translate(&mut self, xkb_code: u32, mods: u32) -> Keysym {
        self.state.update_mask(mods, 0, 0, 0, 0, self.group);
        self.state.key_get_one_sym(Keycode::new(xkb_code))
    }

    fn mods(&self, shift: bool, caps: bool, level3: bool) -> u32 {
        (if shift { self.shift_mask } else { 0 }) | (if caps { self.lock_mask } else { 0 }) | (if level3 { self.level3_mask } else { 0 })
    }

    /// Label for a character key with the current on-screen modifiers.
    pub fn label(&mut self, code: u16, shift: bool, caps: bool, altgr: bool) -> Option<String> {
        // AltGr sends physical keys, so the local Caps toggle doesn't reach
        // the system. Shift still selects the fourth level where available.
        let level3 = altgr && self.level3_code == Some(KEY_RIGHTALT);
        let mods = self.mods(shift, caps && !level3, level3);
        let sym = self.translate(code as u32 + XKB_OFFSET, mods);
        sym_label(sym)
    }

    /// What pressing a character key types, going through dead-key composition.
    pub fn press(&mut self, code: u16, shift: bool, caps: bool) -> Typed {
        let mods = self.mods(shift, caps, false);
        let sym = self.translate(code as u32 + XKB_OFFSET, mods);
        if sym.raw() == 0 {
            return Typed::Nothing;
        }
        if let Some(compose) = self.compose.as_mut()
            && compose.feed(sym) == compose::FeedResult::Accepted
        {
            match compose.status() {
                compose::Status::Composing => return Typed::Pending,
                compose::Status::Composed => {
                    let text = compose.utf8().unwrap_or_default();
                    compose.reset();
                    return if text.is_empty() { Typed::Nothing } else { Typed::Text(text) };
                }
                compose::Status::Cancelled => {
                    compose.reset();
                    return Typed::Nothing;
                }
                compose::Status::Nothing => {}
            }
        }
        match char::from_u32(xkb::keysym_to_utf32(sym)) {
            Some(ch) if ch != '\0' => Typed::Text(ch.to_string()),
            _ => Typed::Nothing,
        }
    }

    pub fn compose_pending(&self) -> bool {
        self.compose.as_ref().is_some_and(|c| c.status() == compose::Status::Composing)
    }

    pub fn reset_compose(&mut self) {
        if let Some(compose) = self.compose.as_mut() {
            compose.reset();
        }
    }

    /// Whether the ISO key left of Z has a character (unshifted or shifted)
    /// that no key of the ANSI block shows: `< >` on German or French, `\ |`
    /// on UK. Keep the dedicated key even if an AltGr combination can
    /// also produce the character (French Shift+AltGr+Z for `<`).
    pub fn needs_iso_key(&mut self) -> bool {
        let iso = crate::layout::KEY_102ND as u32 + XKB_OFFSET;
        let ansi: Vec<u32> = self.common_codes.iter().map(|&c| c as u32 + XKB_OFFSET).collect();
        for shift in [false, true] {
            let sym = self.translate(iso, self.mods(shift, false, false));
            if xkb::keysym_to_utf32(sym) == 0 {
                continue;
            }
            let shown = ansi.iter().any(|&kc| {
                [false, true].iter().any(|&s| {
                    let mods = self.mods(s, false, false);
                    self.translate(kc, mods) == sym
                })
            });
            if !shown {
                return true;
            }
        }
        false
    }

    /// Physical key acting as AltGr in the active layout.
    pub fn level3_code(&self) -> Option<u16> {
        self.level3_code
    }

    /// Keystrokes that type `ch` (and whether Caps Lock must be toggled
    /// around them), or None if the active layout can't type it.
    pub fn plan_char(&mut self, ch: char, caps: bool) -> Option<(Vec<KeyStroke>, bool)> {
        if let Some(strokes) = self.strokes_for_char(ch, caps) {
            return Some((strokes, false));
        }
        if caps {
            return self.strokes_for_char(ch, false).map(|strokes| (strokes, true));
        }
        None
    }

    fn strokes_for_char(&mut self, ch: char, caps: bool) -> Option<Vec<KeyStroke>> {
        if let Some(stroke) = self.stroke_for_sym(xkb::utf32_to_keysym(ch as u32), caps) {
            return Some(vec![stroke]);
        }

        let (dead_name, base) = if let Some(&(_, dead)) = DEAD_FOR_SPACING.iter().find(|(c, _)| *c == ch) {
            (dead, ' ')
        } else {
            let (base, mark) = decompose(ch)?;
            let &(_, dead) = DEAD_FOR_MARK.iter().find(|(m, _)| *m == mark)?;
            (dead, base)
        };
        let dead = self.stroke_for_sym(xkb::keysym_from_name(dead_name, xkb::KEYSYM_NO_FLAGS), caps)?;
        let base = self.stroke_for_sym(xkb::utf32_to_keysym(base as u32), caps)?;
        Some(vec![dead, base])
    }

    fn candidates(&self, sym: Keysym) -> Vec<u32> {
        let Some(entries) = self.by_sym.get(&sym.raw()) else {
            return Vec::new();
        };
        let mut entries: Vec<(u32, u32)> = entries
            .iter()
            .copied()
            .filter(|(kc, _)| {
                let code = kc.saturating_sub(XKB_OFFSET);
                code > 0 && code <= MAX_EVDEV_CODE as u32
            })
            .collect();
        // Prefer keys every keyboard has, then lower shift levels.
        entries.sort_by_key(|&(kc, level)| {
            let common = self.common_codes.contains(&((kc - XKB_OFFSET) as u16));
            (!common, level, kc)
        });
        let mut keycodes = Vec::new();
        for (kc, _) in entries {
            if !keycodes.contains(&kc) {
                keycodes.push(kc);
            }
        }
        keycodes
    }

    fn stroke_for_sym(&mut self, sym: Keysym, caps: bool) -> Option<KeyStroke> {
        if sym.raw() == 0 {
            return None;
        }
        let have_level3 = self.level3_code.is_some();
        for kc in self.candidates(sym) {
            for (shift, level3) in [(false, false), (true, false), (false, true), (true, true)] {
                if level3 && !have_level3 {
                    continue;
                }
                let mods = self.mods(shift, caps, level3);
                if self.translate(kc, mods) == sym {
                    return Some(KeyStroke { code: (kc - XKB_OFFSET) as u16, shift, level3 });
                }
            }
        }
        None
    }

    fn refresh_level3(&mut self) {
        let sym = xkb::keysym_from_name("ISO_Level3_Shift", xkb::KEYSYM_NO_FLAGS);
        // Only keys that are AltGr in the active group: with "us,de", right Alt
        // is AltGr in German but plain Alt in US.
        let codes: Vec<u16> =
            self.candidates(sym).into_iter().filter(|&kc| self.translate(kc, 0) == sym).map(|kc| (kc - XKB_OFFSET) as u16).collect();
        self.level3_code = if codes.contains(&KEY_RIGHTALT) { Some(KEY_RIGHTALT) } else { codes.first().copied() };
    }
}

/// A keymap compiled from XKB names, as the compositor would send it.
#[cfg(test)]
pub fn for_layout(layout: &str, variant: &str) -> SystemKeymap {
    let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let km = xkb::Keymap::new_from_names(&ctx, "evdev", "pc105", layout, variant, None, xkb::KEYMAP_COMPILE_NO_FLAGS).expect("keymap");
    let text = km.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
    SystemKeymap::from_string(text, crate::layout::common_codes()).unwrap()
}

pub fn shift_code() -> u16 {
    KEY_LEFTSHIFT
}

fn sym_label(sym: Keysym) -> Option<String> {
    if sym.raw() == 0 {
        return None;
    }
    if let Some(ch) = char::from_u32(xkb::keysym_to_utf32(sym))
        && ch != '\0'
        && !ch.is_control()
        && !ch.is_whitespace()
    {
        return Some(ch.to_string());
    }
    let name = xkb::keysym_get_name(sym);
    DEAD_LABELS.iter().find(|(n, _)| *n == name).map(|(_, label)| label.to_string())
}

fn compose_table(ctx: &xkb::Context) -> Option<compose::Table> {
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(std::env::var_os)
        .find(|value| !value.is_empty())
        .unwrap_or_else(|| OsString::from("C"));
    compose::Table::new_from_locale(ctx, &locale, compose::COMPILE_NO_FLAGS)
        .or_else(|_| compose::Table::new_from_locale(ctx, &OsString::from("en_US.UTF-8"), compose::COMPILE_NO_FLAGS))
        .ok()
}

/// Split a precomposed Latin letter into base + combining mark (the subset
/// that dead keys can produce). Avoids pulling in a Unicode tables crate.
fn decompose(ch: char) -> Option<(char, char)> {
    const TABLE: &[(char, char, char)] = &[
        ('à', 'a', '\u{300}'),
        ('á', 'a', '\u{301}'),
        ('â', 'a', '\u{302}'),
        ('ã', 'a', '\u{303}'),
        ('ä', 'a', '\u{308}'),
        ('å', 'a', '\u{30a}'),
        ('è', 'e', '\u{300}'),
        ('é', 'e', '\u{301}'),
        ('ê', 'e', '\u{302}'),
        ('ë', 'e', '\u{308}'),
        ('ì', 'i', '\u{300}'),
        ('í', 'i', '\u{301}'),
        ('î', 'i', '\u{302}'),
        ('ï', 'i', '\u{308}'),
        ('ò', 'o', '\u{300}'),
        ('ó', 'o', '\u{301}'),
        ('ô', 'o', '\u{302}'),
        ('õ', 'o', '\u{303}'),
        ('ö', 'o', '\u{308}'),
        ('ù', 'u', '\u{300}'),
        ('ú', 'u', '\u{301}'),
        ('û', 'u', '\u{302}'),
        ('ü', 'u', '\u{308}'),
        ('ý', 'y', '\u{301}'),
        ('ÿ', 'y', '\u{308}'),
        ('ñ', 'n', '\u{303}'),
        ('ç', 'c', '\u{327}'),
        ('ā', 'a', '\u{304}'),
        ('ē', 'e', '\u{304}'),
        ('ī', 'i', '\u{304}'),
        ('ō', 'o', '\u{304}'),
        ('ū', 'u', '\u{304}'),
        ('č', 'c', '\u{30c}'),
        ('š', 's', '\u{30c}'),
        ('ž', 'z', '\u{30c}'),
        ('ř', 'r', '\u{30c}'),
        ('ě', 'e', '\u{30c}'),
        ('ő', 'o', '\u{30b}'),
        ('ű', 'u', '\u{30b}'),
        ('ą', 'a', '\u{328}'),
        ('ę', 'e', '\u{328}'),
        ('ż', 'z', '\u{307}'),
        ('ă', 'a', '\u{306}'),
        ('ğ', 'g', '\u{306}'),
    ];
    let lower: char = ch.to_lowercase().next()?;
    let &(_, base, mark) = TABLE.iter().find(|(c, _, _)| *c == lower)?;
    let base = if ch.is_uppercase() { base.to_ascii_uppercase() } else { base };
    Some((base, mark))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keymap_for(layout: &str, variant: &str) -> SystemKeymap {
        for_layout(layout, variant)
    }

    /// Replay strokes on a fresh xkb state + compose and return the text.
    fn replay(km: &mut SystemKeymap, strokes: &[KeyStroke], caps: bool) -> String {
        let mut state = xkb::State::new(&km.keymap);
        let lock = if caps { km.lock_mask } else { 0 };
        state.update_mask(0, 0, lock, 0, 0, km.group);
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let table = compose::Table::new_from_locale(&ctx, &OsString::from("en_US.UTF-8"), 0).unwrap();
        let mut compose = compose::State::new(&table, 0);
        let mut out = String::new();
        for s in strokes {
            let mut held = Vec::new();
            if s.shift {
                held.push(KEY_LEFTSHIFT);
            }
            if s.level3 {
                held.push(km.level3_code.unwrap());
            }
            for &h in &held {
                state.update_key(Keycode::new(h as u32 + XKB_OFFSET), xkb::KeyDirection::Down);
            }
            let kc = Keycode::new(s.code as u32 + XKB_OFFSET);
            let sym = state.key_get_one_sym(kc);
            compose.feed(sym);
            match compose.status() {
                compose::Status::Composed => {
                    out += &compose.utf8().unwrap();
                    compose.reset();
                }
                compose::Status::Composing => {}
                compose::Status::Cancelled => {
                    out += "<cancelled>";
                    compose.reset();
                }
                compose::Status::Nothing => out += &state.key_get_utf8(kc),
            }
            for &h in held.iter().rev() {
                state.update_key(Keycode::new(h as u32 + XKB_OFFSET), xkb::KeyDirection::Up);
            }
        }
        out
    }

    fn round_trip(layout: &str, variant: &str, group: u32, text: &str) {
        let mut km = keymap_for(layout, variant);
        km.set_group(group);
        for caps in [false, true] {
            for ch in text.chars() {
                let (strokes, toggle) =
                    km.plan_char(ch, caps).unwrap_or_else(|| panic!("{layout}({variant}) can't type {ch:?} caps={caps}"));
                let typed = replay(&mut km, &strokes, caps && !toggle);
                assert_eq!(typed, ch.to_string(), "{layout}({variant}) caps={caps} strokes={strokes:?}");
            }
        }
    }

    const ASCII: &str = " !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~";

    #[test]
    fn layouts_round_trip() {
        round_trip("us", "", 0, ASCII);
        round_trip("de", "", 0, &(ASCII.to_string() + "äöüÄÖÜß€§°µ²³éèêÉÈÊáàâ"));
        round_trip("de", "nodeadkeys", 0, &(ASCII.to_string() + "äöüÄÖÜß€§°"));
        round_trip("fr", "", 0, &(ASCII.to_string() + "éèçàùÉÈÀ€²µ§âêîôûÂÊÎÔÛäëïöüÿ"));
        round_trip("se", "", 0, &(ASCII.to_string() + "åäöÅÄÖ€§½éÉüÜ"));
        round_trip("us", "intl", 0, &(ASCII.to_string() + "áéíóúÁÉÍÓÚäëïöüçñÑ€ß"));
        round_trip("ru", "", 0, "привет мир ПРИВЕТ ёЁ.,!?\"№;%:*()-_=+");
        round_trip("us,de", "", 1, "Grüße aus Köln! z y Z Y ß ä @ €");
    }

    #[test]
    fn untypeable_is_none() {
        let mut km = keymap_for("us", "");
        assert!(km.plan_char('ä', false).is_none());
        assert!(km.plan_char('€', false).is_none());
    }

    #[test]
    fn prefers_main_keys() {
        let mut km = keymap_for("us", "");
        let (strokes, _) = km.plan_char('(', false).unwrap();
        assert_eq!(strokes, vec![KeyStroke { code: 10, shift: true, level3: false }]);
        let (strokes, _) = km.plan_char('<', false).unwrap();
        assert_eq!(strokes, vec![KeyStroke { code: 51, shift: true, level3: false }]);
    }

    #[test]
    fn labels_and_dead_key_press() {
        let mut km = keymap_for("de", "");
        assert_eq!(km.label(21, false, false, false).as_deref(), Some("z"));
        assert_eq!(km.label(12, true, false, false).as_deref(), Some("?"));
        assert_eq!(km.label(13, false, false, false).as_deref(), Some("´"));
        // dead acute then e -> é
        assert!(matches!(km.press(13, false, false), Typed::Pending));
        match km.press(18, false, false) {
            Typed::Text(t) => assert_eq!(t, "é"),
            _ => panic!("expected é"),
        }
        match km.press(18, true, false) {
            Typed::Text(t) => assert_eq!(t, "E"),
            _ => panic!("expected E"),
        }
    }

    #[test]
    fn altgr_labels_follow_the_layout_and_leave_composition_alone() {
        let mut km = keymap_for("us,de", "");
        km.set_group(1);
        assert_eq!(km.label(16, false, false, true).as_deref(), Some("@"));
        assert_eq!(km.label(18, false, false, true).as_deref(), Some("€"));
        assert!(matches!(km.press(13, false, false), Typed::Pending));
        assert_eq!(km.label(26, false, false, true).as_deref(), Some("¨"));
        assert!(matches!(km.press(18, false, false), Typed::Text(t) if t == "é"));
        km.set_group(0);
        assert_eq!(km.label(16, false, false, true).as_deref(), Some("q"));
    }

    #[test]
    fn altgr_labels_use_shift_but_not_local_caps() {
        let mut km = keymap_for("pl", "");
        for caps in [false, true] {
            assert_eq!(km.label(30, false, caps, true).as_deref(), Some("ą"));
            assert_eq!(km.label(30, true, caps, true).as_deref(), Some("Ą"));
        }
        assert_eq!(km.label(30, false, true, false).as_deref(), Some("A"));
    }

    #[test]
    fn altgr_dead_keys_have_labels() {
        for name in ["dead_belowdot", "dead_belowmacron", "dead_hook", "dead_horn", "dead_stroke"] {
            let sym = xkb::keysym_from_name(name, xkb::KEYSYM_NO_FLAGS);
            assert!(sym_label(sym).is_some_and(|s| !s.is_empty()), "{name}");
        }
    }

    #[test]
    fn right_alt_is_altgr_only_where_the_layout_says() {
        for (layout, want) in [("us", false), ("de", true), ("fr", true), ("gb", true)] {
            let altgr = keymap_for(layout, "").level3_code() == Some(crate::layout::MOD_ALT_R);
            assert_eq!(altgr, want, "{layout}");
        }
    }

    #[test]
    fn iso_key_only_where_needed() {
        for (layout, want) in [("us", false), ("de", true), ("fr", true), ("gb", true), ("ru", true), ("ch", true)] {
            assert_eq!(keymap_for(layout, "").needs_iso_key(), want, "{layout}");
        }
        // The second group of a multi-layout keymap is checked on its own.
        let mut km = keymap_for("us,de", "");
        assert!(!km.needs_iso_key());
        km.set_group(1);
        assert!(km.needs_iso_key());
        km.set_group(0);
        assert!(!km.needs_iso_key());
        // Other layouts in the keymap don't leak in (French alone needs it too).
        let mut km = keymap_for("de,fr,ru,us", "");
        for (group, want) in [(0, true), (1, true), (2, true), (3, false)] {
            km.set_group(group);
            assert_eq!(km.needs_iso_key(), want, "group {group}");
        }
    }
}
