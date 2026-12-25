//! What a click types. Takes a key or suggestion click and returns what to
//! send; knows nothing about Wayland, uinput or the screen, so it can be tested
//! against real XKB layouts.

use crate::keymap::{self, SystemKeymap, Typed};
use crate::layout::{self, Key, Kind};
use crate::modifiers::Modifiers;

/// Something for the app to send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    /// Type text: through the input method when a text field is focused,
    /// otherwise as key presses on the system layout.
    Text(String),
    /// Tap a key through uinput with these keys held.
    Key { code: u16, held: Vec<u16> },
    /// Replace `delete`, just typed, with `text`.
    Replace { delete: String, text: String },
    /// Remember a finished word for suggestions.
    Learn(String),
    /// Remember that the second word was typed right after the first.
    LearnPair(String, String),
}

#[derive(Clone, Copy, PartialEq)]
enum AutoSpace {
    Completion,
    Correction,
}

#[derive(Default)]
pub struct Typing {
    mods: Modifiers,
    caps: bool,
    /// The word being typed, for suggestions.
    word: String,
    /// The last finished word, while only a space has come after it: next
    /// words are suggested for it, and the next word is learned as its pair.
    previous: Option<String>,
    /// A password or other sensitive field: learn nothing.
    pub sensitive: bool,
    /// The last thing typed was an accepted suggestion and the space after
    /// it, so punctuation typed next replaces that space ("hello ." -> "hello.").
    auto_space: Option<AutoSpace>,
    /// What a digit or symbol ended (see `Undo`), until the next key.
    restorable: Option<Undo>,
    /// The last key undid a digit or symbol (see `Undo`).
    undid: bool,
}

/// The state before a digit or symbol ended a word (or the chain after a
/// word's space). If the very next key is Backspace, it deletes that one
/// character and this comes back, undoing a misclick on the number row just
/// below the suggestion strip. Learning the ended word waits for that key.
struct Undo {
    word: String,
    previous: Option<String>,
    /// Learn/LearnPair outputs held back; sent on any key but Backspace.
    learn: Vec<Output>,
}

/// Punctuation that goes right after a word, without a space before it.
fn attaches_to_word(text: &str) -> bool {
    matches!(text, "." | "," | "!" | "?" | ";" | ":")
}

impl Typing {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the word being typed, for previews (`--render-png`).
    pub fn set_word(&mut self, word: &str) {
        self.word = word.to_string();
    }

    pub fn word(&self) -> &str {
        &self.word
    }

    /// The finished word to suggest next words for, if any.
    pub fn previous(&self) -> Option<&str> {
        self.previous.as_deref()
    }

    /// A correction can still be followed by punctuation or a next word,
    /// even after the editor has acknowledged the replacement.
    pub fn after_correction(&self) -> bool {
        self.auto_space == Some(AutoSpace::Correction)
    }

    pub fn caps(&self) -> bool {
        self.caps
    }

    pub fn mods(&self) -> &Modifiers {
        &self.mods
    }

    /// A modifier other than Shift is on, so keys go out as shortcuts.
    pub fn command_active(&self) -> bool {
        self.mods.active().iter().any(|&m| !layout::is_shift(m))
    }

    pub fn shift_active(&self) -> bool {
        self.mods.active().iter().any(|&m| layout::is_shift(m))
    }

    /// Clear one-shot modifiers; locked ones stay.
    pub fn clear_mods(&mut self) {
        self.mods.clear_one_shot();
    }

    /// A click on a modifier. One that's on (one-shot or locked) turns off;
    /// otherwise the key is sent on its own, like tapping the physical key
    /// (Super opens the launcher). Other modifiers are neither added nor used up.
    fn modifier_click(&mut self, code: u16) -> Vec<Output> {
        if self.mods.is_active(code) {
            self.mods.release(code);
            return Vec::new();
        }
        let mut out = vec![Output::Key { code, held: Vec::new() }];
        out.extend(self.end_word(false));
        out
    }

    /// Turn off modifiers whose key is no longer on the keyboard (AltGr after
    /// a switch to a layout without it): nothing could turn them off again.
    pub fn drop_mods(&mut self, present: impl Fn(u16) -> bool) {
        self.mods.retain(present);
    }

    /// The text field changed under us (focus moved, the app reset its
    /// content): forget the word, and a dead key waiting for its letter,
    /// which the app never saw. Learns nothing.
    pub fn field_reset(&mut self, keymap: Option<&mut SystemKeymap>) -> Vec<Output> {
        if let Some(km) = keymap {
            km.reset_compose();
        }
        // A reset can also mean that learning has just been enabled.
        // Do not flush undo's previous word into the new state.
        self.restorable = None;
        self.end_word(false)
    }

    /// A long press (or right click) on a modifier: off -> one key -> locked -> off.
    pub fn long_press(&mut self, code: u16) {
        self.mods.cycle(code);
    }

    pub fn cancel_long_press(&mut self, code: u16, previous: crate::modifiers::Latch) {
        self.mods.restore(code, previous);
    }

    /// A finger rests on a modifier while others type: on until it lifts.
    pub fn hold_modifier(&mut self, code: u16) {
        self.mods.lock(code);
    }

    /// The finger lifted.
    pub fn release_modifier(&mut self, code: u16) {
        self.mods.release(code);
    }

    /// End the current word, learning it if `learn` and it's worth learning.
    /// Anything but a space after it (see `finish_word`) means no next words.
    pub fn end_word(&mut self, learn: bool) -> Vec<Output> {
        self.finish_word(learn, false)
    }

    /// End the current word. `then_space`: a space followed it, so it stays
    /// as the previous word for next-word suggestions.
    fn finish_word(&mut self, learn: bool, then_space: bool) -> Vec<Output> {
        self.auto_space = None;
        let mut out = self.flush_undo();
        let word = std::mem::take(&mut self.word);
        let previous = self.previous.take();
        if !learn || self.sensitive || word.is_empty() {
            return out;
        }
        if let Some(previous) = previous {
            out.push(Output::LearnPair(previous, word.clone()));
        }
        // One-letter words are too short to suggest, but "I" and "a" still pair.
        if word.chars().count() > 1 {
            out.push(Output::Learn(word.clone()));
        }
        if then_space {
            self.previous = Some(word);
        }
        out
    }

    /// A Backspace as the next key would undo the last key (see `Undo`).
    pub fn can_undo(&self) -> bool {
        self.restorable.is_some()
    }

    /// The last key was a Backspace that undid a digit or symbol.
    pub fn undid(&self) -> bool {
        self.undid
    }

    /// Give up the chance to undo: the held-back learning goes out.
    fn flush_undo(&mut self) -> Vec<Output> {
        self.restorable.take().map(|undo| undo.learn).unwrap_or_default()
    }

    /// A click on `key`; `right_click` shifts a character key. A modifier
    /// gets the same click either way (see `modifier_click`).
    pub fn key(&mut self, key: Key, right_click: bool, keymap: Option<&mut SystemKeymap>) -> Vec<Output> {
        // Only the very next key can take back the space after a suggestion.
        let auto_space = self.auto_space.take().is_some();
        // Likewise, only the very next key can undo a digit or symbol.
        self.undid = false;
        let undo = self.restorable.take();
        let undoing = undo.is_some()
            && key.code == layout::KEY_BACKSPACE
            && !self.command_active()
            && !keymap.as_ref().is_some_and(|km| km.compose_pending());
        let mut out = Vec::new();
        if let Some(undo) = undo {
            if undoing {
                // The misclicked character is about to be deleted.
                self.word = undo.word;
                self.previous = undo.previous;
                self.undid = true;
                out.push(Output::Key { code: key.code, held: self.mods.active() });
                self.clear_mods();
                return out;
            }
            out.extend(undo.learn);
        }
        match key.kind {
            Kind::Resize => return out,
            Kind::Modifier(_) => {
                out.extend(self.modifier_click(key.code));
                return out;
            }
            Kind::Caps => {
                self.caps = !self.caps;
                if let Some(km) = keymap {
                    km.reset_compose();
                }
                return out;
            }
            Kind::Special(_) => {
                let backspace = key.code == layout::KEY_BACKSPACE && !self.command_active();
                if backspace
                    && let Some(km) = keymap
                    && km.compose_pending()
                {
                    // The accent is pending locally. The app has nothing to delete.
                    km.reset_compose();
                } else {
                    out.push(Output::Key { code: key.code, held: self.mods.active() });
                    if !backspace {
                        let learn = matches!(key.code, layout::KEY_ENTER | layout::KEY_TAB);
                        out.extend(self.end_word(learn));
                    } else if self.word.pop().is_none() {
                        // The space after the previous word is gone.
                        self.previous = None;
                    }
                }
            }
            Kind::Space | Kind::Char => match keymap {
                Some(km) if !self.command_active() => {
                    let shift = right_click || self.shift_active();
                    if let Typed::Text(text) = km.press(key.code, shift, self.caps) {
                        let wordy = text.chars().all(|c| c.is_alphabetic() || c == '\'');
                        let replaced = auto_space && attaches_to_word(&text);
                        if replaced {
                            out.push(Output::Replace { delete: " ".into(), text: text.clone() });
                        } else {
                            out.push(Output::Text(text.clone()));
                        }
                        if wordy {
                            self.word.push_str(&text);
                        } else if text != " " && !replaced && text.chars().count() == 1 {
                            // One Backspace deletes exactly this character, so
                            // keep what it ended in case that comes next.
                            let (word, previous) = (self.word.clone(), self.previous.clone());
                            let learn = self.finish_word(true, false);
                            self.restorable = Some(Undo { word, previous, learn });
                        } else {
                            out.extend(self.finish_word(true, text == " "));
                        }
                    }
                }
                _ => {
                    let mut held = self.mods.active();
                    if right_click && !self.shift_active() {
                        held.push(keymap::shift_code());
                    }
                    out.push(Output::Key { code: key.code, held });
                    out.extend(self.end_word(false));
                }
            },
        }
        self.clear_mods();
        out
    }

    /// A click on a suggestion: complete the word and add a space.
    pub fn accept(&mut self, suggestion: &str) -> Vec<Output> {
        let mut out = self.flush_undo();
        let typed = std::mem::take(&mut self.word);
        let (edit, space) = match suggestion.strip_prefix(typed.as_str()) {
            Some(rest) => (Output::Text(format!("{rest} ")), AutoSpace::Completion),
            // e.g. "dont" -> "don't": replace the typed word.
            None => (Output::Replace { delete: typed, text: format!("{suggestion} ") }, AutoSpace::Correction),
        };
        out.push(edit);
        self.word = suggestion.to_string();
        out.extend(self.finish_word(true, true));
        self.auto_space = Some(space);
        self.clear_mods();
        out
    }
}

/// Finished words (`Output::Learn`, `Output::LearnPair`) waiting for their
/// field to show them. A word is learned only once the field shows it right
/// before the cursor, so a field that never does, such as a terminal behind
/// a field that seemed to have focus, learns nothing.
#[derive(Default)]
pub struct Unconfirmed(Vec<Output>);

impl Unconfirmed {
    /// Hold `learning` until its field shows it. Learning held for an
    /// earlier word is dropped: that word never showed.
    pub fn hold(&mut self, learning: Output) {
        let word = learned_word(&learning).to_string();
        self.0.retain(|held| learned_word(held) == word);
        self.0.push(learning);
    }

    /// Take the learning the field now shows. `shows` gets a word, or the
    /// word before it and the word, and says whether they are the last words
    /// before the cursor in the field's report of its text.
    pub fn confirmed(&mut self, shows: impl Fn(&[&str]) -> bool) -> Vec<Output> {
        let (shown, waiting) = std::mem::take(&mut self.0).into_iter().partition(|learning| match learning {
            Output::Learn(word) => shows(&[word]),
            Output::LearnPair(previous, word) => shows(&[previous, word]),
            _ => false,
        });
        self.0 = waiting;
        shown
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// The word an `Output::Learn` or `Output::LearnPair` is for.
fn learned_word(output: &Output) -> &str {
    match output {
        Output::Learn(word) | Output::LearnPair(_, word) => word,
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{KEY_BACKSPACE, KEY_ENTER, KEY_SPACE, MOD_ALT_R, MOD_CTRL_L, MOD_SHIFT_L, MOD_SHIFT_R, MOD_SUPER_L};

    const KEY_A: u16 = 30;
    const KEY_C: u16 = 46;
    const KEY_E: u16 = 18;
    const KEY_H: u16 = 35;
    const KEY_I: u16 = 23;
    const KEY_M: u16 = 50;
    const KEY_Q: u16 = 16;
    const KEY_1: u16 = 2;
    const KEY_4: u16 = 5;
    const KEY_5: u16 = 6;
    const KEY_9: u16 = 10;
    const KEY_O: u16 = 24;
    const KEY_R: u16 = 19;
    const KEY_W: u16 = 17;
    const KEY_L: u16 = 38;
    const KEY_MINUS: u16 = 12;
    const KEY_SEMICOLON: u16 = 39;
    const KEY_COMMA: u16 = 51;
    const KEY_DOT: u16 = 52;
    const KEY_SLASH: u16 = 53;
    /// Left of 1: `^` (dead) on German.
    const KEY_GRAVE: u16 = 41;

    fn find(code: u16) -> Key {
        [false, true]
            .iter()
            .flat_map(|&iso| layout::rows(iso, true))
            .flatten()
            .find(|k| k.code == code)
            .unwrap_or_else(|| panic!("no key {code}"))
    }

    struct Test {
        typing: Typing,
        km: SystemKeymap,
    }

    impl Test {
        fn new(layout: &str) -> Self {
            Test { typing: Typing::new(), km: keymap::for_layout(layout, "") }
        }

        fn click(&mut self, code: u16) -> Vec<Output> {
            self.typing.key(find(code), false, Some(&mut self.km))
        }

        fn right_click(&mut self, code: u16) -> Vec<Output> {
            self.typing.key(find(code), true, Some(&mut self.km))
        }

        /// Long-press a modifier once: armed for one key.
        fn arm(&mut self, code: u16) {
            self.typing.long_press(code);
        }

        /// Long-press a modifier twice: locked.
        fn lock(&mut self, code: u16) {
            self.typing.long_press(code);
            self.typing.long_press(code);
        }

        /// Click keys and collect the text they type.
        fn type_keys(&mut self, codes: &[u16]) -> String {
            let mut text = String::new();
            for &code in codes {
                for o in self.click(code) {
                    if let Output::Text(t) = o {
                        text += &t;
                    }
                }
            }
            text
        }
    }

    fn text(s: &str) -> Output {
        Output::Text(s.into())
    }

    #[test]
    fn letters_type_and_build_the_word() {
        let mut t = Test::new("us");
        assert_eq!(t.click(KEY_H), [text("h")]);
        assert_eq!(t.click(KEY_I), [text("i")]);
        assert_eq!(t.typing.word(), "hi");
    }

    #[test]
    fn space_ends_the_word_and_learns_it() {
        let mut t = Test::new("us");
        t.type_keys(&[KEY_H, KEY_I]);
        assert_eq!(t.click(KEY_SPACE), [text(" "), Output::Learn("hi".into())]);
        assert_eq!(t.typing.word(), "");
    }

    #[test]
    fn one_letter_words_and_password_fields_learn_nothing() {
        let mut t = Test::new("us");
        t.click(KEY_A);
        assert_eq!(t.click(KEY_SPACE), [text(" ")]);
        t.typing.sensitive = true;
        t.type_keys(&[KEY_H, KEY_I]);
        assert_eq!(t.click(KEY_ENTER), [Output::Key { code: KEY_ENTER, held: vec![] }]);
    }

    #[test]
    fn shift_long_press_arms_it_and_a_second_locks_it() {
        let mut t = Test::new("us");
        t.arm(MOD_SHIFT_L);
        assert_eq!(t.type_keys(&[KEY_H, KEY_I]), "Hi");
        t.lock(MOD_SHIFT_L);
        assert_eq!(t.type_keys(&[KEY_H, KEY_I, KEY_1]), "HI!");
        // A third long press turns it off.
        t.typing.long_press(MOD_SHIFT_L);
        assert_eq!(t.type_keys(&[KEY_H]), "h");
    }

    #[test]
    fn clicking_an_active_modifier_turns_it_off() {
        let mut t = Test::new("us");
        for code in [MOD_SHIFT_L, MOD_CTRL_L, MOD_SUPER_L] {
            t.arm(code);
            assert!(t.click(code).is_empty());
            assert!(!t.typing.mods().is_active(code));
            t.lock(code);
            assert!(t.click(code).is_empty());
            assert!(!t.typing.mods().is_active(code));
        }
        assert_eq!(t.type_keys(&[KEY_H]), "h");
    }

    const SUPER_ALONE: [Output; 1] = [Output::Key { code: MOD_SUPER_L, held: vec![] }];

    #[test]
    fn super_click_sends_super_alone() {
        let mut t = Test::new("us");
        t.type_keys(&[KEY_H, KEY_I]);
        assert_eq!(t.click(MOD_SUPER_L), SUPER_ALONE);
        assert_eq!(t.typing.word(), "");
        // Nothing stays armed: the next key types normally, and every click
        // opens the launcher.
        assert_eq!(t.click(KEY_E), [text("e")]);
        assert_eq!(t.click(MOD_SUPER_L), SUPER_ALONE);
        assert_eq!(t.click(MOD_SUPER_L), SUPER_ALONE);
        assert!(!t.typing.mods().is_active(MOD_SUPER_L));
    }

    #[test]
    fn super_click_leaves_other_modifiers_out_and_untouched() {
        let mut t = Test::new("us");
        t.lock(MOD_CTRL_L);
        t.arm(MOD_SHIFT_L);
        assert_eq!(t.click(MOD_SUPER_L), SUPER_ALONE);
        assert_eq!(t.typing.mods().active(), vec![MOD_CTRL_L, MOD_SHIFT_L]);
    }

    #[test]
    fn super_long_press_arms_it_for_a_shortcut() {
        let mut t = Test::new("us");
        t.arm(MOD_SUPER_L);
        assert_eq!(t.click(KEY_E), [Output::Key { code: KEY_E, held: vec![MOD_SUPER_L] }]);
        assert_eq!(t.click(KEY_E), [text("e")]);
    }

    #[test]
    fn super_second_long_press_locks_it() {
        let mut t = Test::new("us");
        t.lock(MOD_SUPER_L);
        assert_eq!(t.click(KEY_E), [Output::Key { code: KEY_E, held: vec![MOD_SUPER_L] }]);
        assert_eq!(t.click(KEY_E), [Output::Key { code: KEY_E, held: vec![MOD_SUPER_L] }]);
        assert!(t.click(MOD_SUPER_L).is_empty()); // unlock, no launcher
        assert_eq!(t.click(KEY_E), [text("e")]);
    }

    #[test]
    fn right_shift_works_like_left() {
        let mut t = Test::new("us");
        t.arm(MOD_SHIFT_R);
        assert_eq!(t.type_keys(&[KEY_H, KEY_I]), "Hi");
        t.lock(MOD_SHIFT_R);
        assert_eq!(t.type_keys(&[KEY_H, KEY_1]), "H!");
    }

    #[test]
    fn caps_shifts_letters_but_not_digits() {
        let mut t = Test::new("us");
        t.click(layout::KEY_CAPSLOCK);
        assert!(t.typing.caps());
        assert_eq!(t.type_keys(&[KEY_H, KEY_I, KEY_1]), "HI1");
        t.click(layout::KEY_CAPSLOCK);
        assert_eq!(t.type_keys(&[KEY_H]), "h");
    }

    #[test]
    fn right_click_shifts_one_key_without_touching_modifiers() {
        let mut t = Test::new("us");
        assert_eq!(t.right_click(KEY_1), [text("!")]);
        assert!(!t.typing.shift_active());
        assert_eq!(t.type_keys(&[KEY_1]), "1");
    }

    #[test]
    fn ctrl_makes_a_shortcut_and_ends_the_word() {
        let mut t = Test::new("us");
        t.type_keys(&[KEY_H, KEY_I]);
        t.arm(MOD_CTRL_L);
        assert_eq!(t.click(KEY_C), [Output::Key { code: KEY_C, held: vec![MOD_CTRL_L] }]);
        assert_eq!(t.typing.word(), "");
        // One-shot: the next key types normally.
        assert_eq!(t.click(KEY_C), [text("c")]);
    }

    #[test]
    fn esc_takes_modifiers_like_any_key() {
        let mut t = Test::new("us");
        t.type_keys(&[KEY_H, KEY_I]);
        t.arm(MOD_CTRL_L);
        let out = t.typing.key(layout::ESC, false, Some(&mut t.km));
        assert_eq!(out, [Output::Key { code: layout::KEY_ESC, held: vec![MOD_CTRL_L] }]);
        assert_eq!(t.typing.word(), "");
        // One-shot Ctrl was used up by Esc.
        assert_eq!(t.click(KEY_C), [text("c")]);
    }

    #[test]
    fn right_click_with_ctrl_adds_shift() {
        let mut t = Test::new("us");
        t.arm(MOD_CTRL_L);
        let held = vec![MOD_CTRL_L, keymap::shift_code()];
        assert_eq!(t.right_click(KEY_C), [Output::Key { code: KEY_C, held }]);
    }

    #[test]
    fn altgr_goes_to_the_system_as_a_held_key() {
        // German AltGr+Q is @: sent as keys so the system layout makes it.
        let mut t = Test::new("de");
        t.arm(MOD_ALT_R);
        assert_eq!(t.click(KEY_Q), [Output::Key { code: KEY_Q, held: vec![MOD_ALT_R] }]);
    }

    #[test]
    fn backspace_edits_the_word() {
        let mut t = Test::new("us");
        t.type_keys(&[KEY_H, KEY_I]);
        assert_eq!(t.click(KEY_BACKSPACE), [Output::Key { code: KEY_BACKSPACE, held: vec![] }]);
        assert_eq!(t.typing.word(), "h");
        // Ctrl+Backspace deletes a whole word in most apps: drop ours.
        t.arm(MOD_CTRL_L);
        t.click(KEY_BACKSPACE);
        assert_eq!(t.typing.word(), "");
    }

    #[test]
    fn dead_keys_compose_and_backspace_cancels_them() {
        let mut t = Test::new("de");
        assert_eq!(t.type_keys(&[KEY_GRAVE, KEY_E]), "ê");
        assert_eq!(t.typing.word(), "ê");
        t.click(KEY_GRAVE);
        t.click(KEY_BACKSPACE);
        // The pending accent is dropped, not a letter of the word.
        assert_eq!(t.typing.word(), "ê");
        assert_eq!(t.type_keys(&[KEY_E]), "e");
    }

    #[test]
    fn backspace_cancelling_a_dead_key_sends_nothing_to_the_app() {
        let mut t = Test::new("de");
        assert_eq!(t.click(KEY_E), [text("e")]);
        assert!(t.click(KEY_GRAVE).is_empty());
        assert!(t.km.compose_pending());
        assert!(t.click(KEY_BACKSPACE).is_empty());
        assert!(!t.km.compose_pending());
        assert_eq!(t.typing.word(), "e");
        // The next Backspace really does delete the letter.
        assert_eq!(t.click(KEY_BACKSPACE), [Output::Key { code: KEY_BACKSPACE, held: vec![] }]);
        assert_eq!(t.typing.word(), "");
    }

    #[test]
    fn a_reset_discards_learning_held_by_undo() {
        for last in [KEY_DOT, KEY_5] {
            let mut t = Test::new("us");
            t.type_keys(&[KEY_H, KEY_I, last]);
            assert!(t.typing.can_undo());
            assert!(t.typing.field_reset(Some(&mut t.km)).is_empty());
            assert!(!t.typing.can_undo());
            assert_eq!(t.typing.previous(), None);
        }
    }

    #[test]
    fn a_field_reset_cancels_a_pending_dead_key() {
        let mut t = Test::new("de");
        assert!(t.click(KEY_GRAVE).is_empty());
        assert!(t.km.compose_pending());
        t.typing.field_reset(Some(&mut t.km));
        assert!(!t.km.compose_pending());
        assert_eq!(t.click(KEY_E), [text("e")]);
    }

    #[test]
    fn drop_mods_turns_off_a_vanished_modifier() {
        let mut t = Test::new("de");
        t.typing.long_press(MOD_ALT_R);
        t.typing.long_press(MOD_ALT_R); // AltGr locked
        t.typing.drop_mods(|code| code != MOD_ALT_R);
        assert!(!t.typing.mods().is_active(MOD_ALT_R));
    }

    #[test]
    fn caps_cancels_a_pending_dead_key() {
        let mut t = Test::new("de");
        t.click(KEY_GRAVE);
        t.click(layout::KEY_CAPSLOCK);
        assert_eq!(t.type_keys(&[KEY_E]), "E");
    }

    #[test]
    fn suggestion_completes_the_word() {
        let mut t = Test::new("us");
        t.type_keys(&[KEY_H, KEY_E]);
        assert_eq!(t.typing.accept("hello"), [text("llo "), Output::Learn("hello".into())]);
        assert_eq!(t.typing.word(), "");
    }

    #[test]
    fn suggestion_that_changes_the_word_replaces_it() {
        let mut t = Test::new("us");
        t.typing.word = "dont".into();
        let out = t.typing.accept("don't");
        assert_eq!(out[0], Output::Replace { delete: "dont".into(), text: "don't ".into() });
    }

    #[test]
    fn a_correction_can_be_abandoned_without_deleting_or_learning() {
        let mut t = Test::new("us");
        t.typing.set_word("ill");
        t.typing.accept("I'll");
        assert!(t.typing.after_correction());
        assert_eq!(t.typing.previous(), Some("I'll"));
        assert!(t.typing.field_reset(Some(&mut t.km)).is_empty());
        assert!(!t.typing.after_correction());
        assert_eq!(t.typing.previous(), None);
        assert_eq!(t.click(KEY_DOT), [text(".")]);
    }

    #[test]
    fn only_an_immediate_word_replacement_counts_as_a_correction() {
        let mut t = Test::new("us");
        t.typing.set_word("hel");
        t.typing.accept("hello");
        assert!(!t.typing.after_correction());
        t.typing.set_word("ill");
        t.typing.accept("I'll");
        assert!(t.typing.after_correction());
        assert_eq!(t.click(KEY_DOT), [Output::Replace { delete: " ".into(), text: ".".into() }]);
        assert!(!t.typing.after_correction());
        t.typing.set_word("dont");
        t.typing.accept("don't");
        t.typing.accept("go");
        assert!(!t.typing.after_correction());
        assert_eq!(t.typing.previous(), Some("go"));
    }

    #[test]
    fn punctuation_after_a_suggestion_takes_the_space() {
        for (code, shift, mark) in [
            (KEY_DOT, false, "."),
            (KEY_COMMA, false, ","),
            (KEY_1, true, "!"),
            (KEY_SLASH, true, "?"),
            (KEY_SEMICOLON, false, ";"),
            (KEY_SEMICOLON, true, ":"),
        ] {
            let mut t = Test::new("us");
            t.type_keys(&[KEY_H, KEY_E]);
            t.typing.accept("hello");
            let out = if shift { t.right_click(code) } else { t.click(code) };
            assert_eq!(out, [Output::Replace { delete: " ".into(), text: mark.into() }], "{mark}");
        }
    }

    #[test]
    fn only_the_next_key_takes_the_space() {
        let mut t = Test::new("us");
        t.typing.accept("hello");
        t.click(KEY_A);
        assert_eq!(t.click(KEY_DOT)[0], text("."));
        // A second mark after the first one stays as typed: "hello.."
        t.typing.accept("hello");
        t.click(KEY_DOT);
        assert_eq!(t.click(KEY_DOT), [text(".")]);
    }

    #[test]
    fn other_characters_keep_the_space() {
        let mut t = Test::new("us");
        t.typing.accept("hello");
        assert_eq!(t.right_click(KEY_9), [text("(")]);
        t.typing.accept("hello");
        assert_eq!(t.click(KEY_MINUS), [text("-")]);
    }

    #[test]
    fn a_reset_or_backspace_cancels_taking_the_space() {
        let mut t = Test::new("us");
        t.typing.accept("hello");
        t.typing.end_word(false);
        assert_eq!(t.click(KEY_DOT), [text(".")]);
        t.typing.accept("hello");
        t.click(KEY_BACKSPACE);
        assert_eq!(t.click(KEY_DOT), [text(".")]);
    }

    #[test]
    fn a_space_keeps_the_word_for_next_words() {
        let mut t = Test::new("us");
        t.type_keys(&[KEY_H, KEY_I]);
        assert_eq!(t.typing.previous(), None);
        t.click(KEY_SPACE);
        assert_eq!(t.typing.previous(), Some("hi"));
        // Typing the next word keeps it until that word is finished.
        t.type_keys(&[KEY_A]);
        assert_eq!(t.typing.previous(), Some("hi"));
    }

    #[test]
    fn finishing_the_next_word_learns_the_pair() {
        let mut t = Test::new("us");
        t.type_keys(&[KEY_I, KEY_SPACE, KEY_A, KEY_M]);
        let out = t.click(KEY_SPACE);
        assert!(out.contains(&Output::LearnPair("i".into(), "am".into())), "{out:?}");
        assert!(out.contains(&Output::Learn("am".into())));
        assert_eq!(t.typing.previous(), Some("am"));
    }

    #[test]
    fn an_accepted_suggestion_pairs_and_chains() {
        let mut t = Test::new("us");
        t.type_keys(&[KEY_H, KEY_I, KEY_SPACE]);
        let out = t.typing.accept("there");
        assert!(out.contains(&Output::LearnPair("hi".into(), "there".into())), "{out:?}");
        assert_eq!(t.typing.previous(), Some("there"));
    }

    #[test]
    fn punctuation_enter_and_resets_end_the_chain() {
        let mut t = Test::new("us");
        t.type_keys(&[KEY_H, KEY_I]);
        t.click(KEY_DOT);
        assert_eq!(t.typing.previous(), None);
        t.type_keys(&[KEY_H, KEY_I, KEY_SPACE]);
        t.click(KEY_ENTER);
        assert_eq!(t.typing.previous(), None);
        t.type_keys(&[KEY_H, KEY_I, KEY_SPACE]);
        t.typing.end_word(false);
        assert_eq!(t.typing.previous(), None);
        // After punctuation, the next word doesn't pair with the one before it.
        t.type_keys(&[KEY_H, KEY_I, KEY_DOT, KEY_SPACE, KEY_A, KEY_M]);
        assert!(!t.click(KEY_SPACE).iter().any(|o| matches!(o, Output::LearnPair(..))));
    }

    #[test]
    fn backspace_after_a_misclicked_digit_or_symbol_brings_next_words_back() {
        let mut t = Test::new("us");
        // "how " then a misclick on the number row, then Backspace.
        t.type_keys(&[KEY_H, KEY_O, KEY_W, KEY_SPACE, KEY_4]);
        assert_eq!(t.typing.previous(), None);
        t.click(KEY_BACKSPACE);
        assert_eq!(t.typing.previous(), Some("how"));
        // The pair is still learned.
        t.type_keys(&[KEY_A, KEY_R, KEY_E]);
        assert!(t.click(KEY_SPACE).contains(&Output::LearnPair("how".into(), "are".into())));
        // Same for a symbol.
        t.type_keys(&[KEY_MINUS]);
        t.click(KEY_BACKSPACE);
        assert_eq!(t.typing.previous(), Some("are"));
    }

    #[test]
    fn only_the_very_next_backspace_brings_the_word_back() {
        let mut t = Test::new("us");
        // Two misclicks: the first Backspace deletes only the second one.
        t.type_keys(&[KEY_H, KEY_I, KEY_SPACE, KEY_4, KEY_5]);
        t.click(KEY_BACKSPACE);
        t.click(KEY_BACKSPACE);
        assert_eq!(t.typing.previous(), None);
        // Punctuation that replaced a suggestion's space: the space is gone.
        t.type_keys(&[KEY_H, KEY_I, KEY_SPACE]);
        t.typing.accept("there");
        t.click(KEY_DOT);
        t.click(KEY_BACKSPACE);
        assert_eq!(t.typing.previous(), None);
    }

    #[test]
    fn backspace_after_a_misclick_mid_word_brings_the_word_back() {
        let mut t = Test::new("us");
        // "how hel", then "5" instead of a suggestion, then Backspace.
        t.type_keys(&[KEY_H, KEY_O, KEY_W, KEY_SPACE, KEY_H, KEY_E, KEY_L]);
        let out = t.click(KEY_5);
        assert_eq!(t.typing.word(), "");
        // Nothing is learned yet: "hel" + "5" may be a misclick.
        assert!(!out.iter().any(|o| matches!(o, Output::Learn(_) | Output::LearnPair(..))), "{out:?}");
        assert_eq!(t.click(KEY_BACKSPACE), [Output::Key { code: KEY_BACKSPACE, held: vec![] }]);
        assert_eq!(t.typing.word(), "hel");
        assert_eq!(t.typing.previous(), Some("how"));
        // Finishing the word learns it, and the pair, as if nothing happened.
        t.type_keys(&[KEY_L, KEY_O]);
        let out = t.click(KEY_SPACE);
        assert!(out.contains(&Output::LearnPair("how".into(), "hello".into())), "{out:?}");
        assert!(out.contains(&Output::Learn("hello".into())));
    }

    #[test]
    fn a_word_ended_by_a_digit_or_symbol_is_learned_on_the_next_key() {
        let mut t = Test::new("us");
        // "well-known": the hyphen is meant, so the next key sends the learning.
        t.type_keys(&[KEY_W, KEY_E, KEY_L, KEY_L]);
        assert!(!t.click(KEY_MINUS).contains(&Output::Learn("well".into())));
        let out = t.click(KEY_A);
        assert!(out.contains(&Output::Learn("well".into())), "{out:?}");
        assert_eq!(t.typing.word(), "a");
        // Accepting a suggestion, or the word ending some other way, sends it too.
        t.typing.end_word(false);
        t.type_keys(&[KEY_W, KEY_E, KEY_L, KEY_L, KEY_4]);
        assert!(t.typing.accept("are").contains(&Output::Learn("well".into())));
        t.type_keys(&[KEY_W, KEY_E, KEY_L, KEY_L, KEY_4]);
        assert!(t.typing.end_word(false).contains(&Output::Learn("well".into())));
        // So does arming a modifier.
        t.type_keys(&[KEY_W, KEY_E, KEY_L, KEY_L, KEY_4]);
        assert!(t.click(MOD_CTRL_L).contains(&Output::Learn("well".into())));
    }

    #[test]
    fn backspacing_the_space_ends_the_chain() {
        let mut t = Test::new("us");
        t.type_keys(&[KEY_H, KEY_I, KEY_SPACE]);
        t.click(KEY_BACKSPACE);
        assert_eq!(t.typing.previous(), None);
    }

    #[test]
    fn password_fields_keep_no_previous_word_and_learn_no_pairs() {
        let mut t = Test::new("us");
        t.typing.sensitive = true;
        t.type_keys(&[KEY_I, KEY_SPACE, KEY_A, KEY_M]);
        assert_eq!(t.typing.previous(), None);
        assert_eq!(t.click(KEY_SPACE), [text(" ")]);
    }

    #[test]
    fn suggestion_clears_one_shot_shift() {
        let mut t = Test::new("us");
        t.type_keys(&[KEY_H]);
        t.arm(MOD_SHIFT_L);
        t.typing.accept("hello");
        assert!(!t.typing.shift_active());
    }

    #[test]
    fn without_a_keymap_keys_go_out_as_keys() {
        let mut typing = Typing::new();
        let out = typing.key(find(KEY_A), false, None);
        assert_eq!(out, [Output::Key { code: KEY_A, held: vec![] }]);
    }

    /// A text field that shows what is typed in it, and the learning its
    /// reports confirm. Learning is checked when it is held, against the
    /// field's last report and what was committed since, then against the
    /// reports of what the click typed.
    struct Field {
        text: String,
        /// Whether the field reports its text: a terminal behind a field
        /// that seemed to have focus never does.
        reports: bool,
        /// Enter starts a new paragraph, which Qt fields report on its own.
        paragraphs: bool,
        /// Reports a change only when the next one comes, as Firefox on
        /// Fedora does.
        lags: bool,
        report: String,
        /// Edits sent since the report, as (deleted, inserted). Keys are
        /// left out, as `Sink` leaves them out.
        pending: Vec<(String, String)>,
        held: Unconfirmed,
        learned: Vec<Output>,
    }

    impl Field {
        fn new(reports: bool) -> Self {
            Field {
                text: String::new(),
                reports,
                paragraphs: true,
                lags: false,
                report: String::new(),
                pending: vec![],
                held: Unconfirmed::default(),
                learned: vec![],
            }
        }

        fn send(&mut self, outputs: Vec<Output>) {
            // The text before each change this click makes, and its edit.
            let mut changes = vec![];
            for output in outputs {
                let before = self.text.clone();
                let edit = match output {
                    Output::Text(t) => (String::new(), t),
                    Output::Replace { delete, text } => (delete, text),
                    Output::Key { code, .. } => {
                        match code {
                            KEY_BACKSPACE => drop(self.text.pop()),
                            KEY_ENTER if self.paragraphs => self.text.clear(),
                            KEY_ENTER => self.text += "\n",
                            _ => {}
                        }
                        changes.push((before, None));
                        continue;
                    }
                    learning => {
                        self.held.hold(learning);
                        self.confirm(false);
                        continue;
                    }
                };
                self.text.truncate(self.text.len() - edit.0.len());
                self.text += &edit.1;
                self.pending.push(edit.clone());
                changes.push((before, Some(edit)));
            }
            if self.reports && !changes.is_empty() {
                if self.lags {
                    // Everything but the last change is reported.
                    let (before, edit) = changes.pop().unwrap();
                    self.report = before;
                    self.pending = edit.into_iter().collect();
                } else {
                    self.report = self.text.clone();
                    self.pending.clear();
                }
                self.confirm(true);
            }
        }

        /// As `Sink::shows_words` does.
        fn confirm(&mut self, reported: bool) {
            let report = &self.report;
            let mut expected = report.clone();
            for (delete, insert) in &self.pending {
                expected.truncate(expected.len() - delete.len());
                expected += insert;
            }
            self.learned.extend(self.held.confirmed(|words| {
                crate::sink::field_shows(report, &expected, words) || (reported && crate::sink::field_shows(report, report, words))
            }));
        }
    }

    fn learn(word: &str) -> Output {
        Output::Learn(word.into())
    }

    fn pair(previous: &str, word: &str) -> Output {
        Output::LearnPair(previous.into(), word.into())
    }

    #[test]
    fn a_word_is_learned_once_its_field_shows_it() {
        let mut t = Test::new("us");
        let mut f = Field::new(true);
        for code in [KEY_H, KEY_I, KEY_SPACE, KEY_H, KEY_E, KEY_L] {
            f.send(t.click(code));
        }
        assert_eq!(f.learned, [learn("hi")]);
        // A suggestion shows in the report after it.
        f.send(t.typing.accept("hello"));
        assert_eq!(f.report, "hi hello ");
        assert_eq!(f.learned, [learn("hi"), pair("hi", "hello"), learn("hello")]);
        // Ended by Enter, which Qt reports as a new, empty paragraph.
        for code in [KEY_W, KEY_E, KEY_ENTER] {
            f.send(t.click(code));
        }
        assert_eq!(f.report, "");
        assert_eq!(f.learned[3..], [pair("hello", "we"), learn("we")]);
        // Ended by a digit: learned on the next key.
        for code in [KEY_W, KEY_E, KEY_5, KEY_A] {
            f.send(t.click(code));
        }
        assert_eq!(f.learned[5..], [learn("we")]);
        // A field that reports the whole text, with the newline.
        let mut t = Test::new("us");
        let mut f = Field::new(true);
        f.paragraphs = false;
        for code in [KEY_H, KEY_I, KEY_ENTER] {
            f.send(t.click(code));
        }
        f.send(t.typing.accept("hello"));
        assert_eq!(f.report, "hi\nhello ");
        assert_eq!(f.learned, [learn("hi"), learn("hello")]);
    }

    #[test]
    fn a_field_that_reports_late_still_shows_the_words() {
        let mut t = Test::new("us");
        let mut f = Field::new(true);
        f.lags = true;
        f.paragraphs = false;
        for code in [KEY_H, KEY_I, KEY_SPACE, KEY_W, KEY_E, KEY_ENTER] {
            f.send(t.click(code));
        }
        assert_eq!(f.learned, [learn("hi"), pair("hi", "we"), learn("we")]);
        f.send(t.click(KEY_H));
        f.send(t.typing.accept("hello"));
        // Only "h" has been reported. The next commit confirms the suggestion.
        assert_eq!(f.learned.len(), 3);
        // The replacement needs its own report too.
        for code in [KEY_I, KEY_M] {
            f.send(t.click(code));
        }
        f.send(t.typing.accept("I'm"));
        assert_eq!(f.report, "hi we\nhello im");
        assert_eq!(f.learned[3..], [learn("hello")]);
        f.send(t.click(KEY_A));
        assert_eq!(f.report, "hi we\nhello I'm ");
        assert_eq!(f.learned[4..], [pair("hello", "I'm"), learn("I'm")]);
    }

    #[test]
    fn a_field_that_never_shows_the_words_learns_nothing() {
        let mut t = Test::new("us");
        let mut f = Field::new(false);
        // Its last report, from before it lost focus.
        f.report = "so hello ".into();
        for code in [KEY_H, KEY_I, KEY_SPACE, KEY_W, KEY_E, KEY_SPACE] {
            f.send(t.click(code));
        }
        f.send(t.typing.accept("hello"));
        assert_eq!(f.text, "hi we hello ");
        assert!(f.learned.is_empty());
        // Only the last word's learning is still held, and the field changing drops it.
        assert_eq!(f.held.confirmed(|_| true), [pair("we", "hello"), learn("hello")]);
        f.held.hold(learn("we"));
        f.held.clear();
        assert!(f.held.confirmed(|_| true).is_empty());
    }
}
