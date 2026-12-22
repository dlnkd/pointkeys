//! Where typed output goes: the Wayland input method when a text field is
//! focused, key presses (keys.rs) otherwise. Hides which path is used, and the
//! workaround for clients that drop input-method text without saying so.

use std::collections::VecDeque;

use wayland_protocols::wp::input_method::zv1::client::zwp_input_method_context_v1::{self, ZwpInputMethodContextV1};

use crate::keymap::{self, SystemKeymap};
use crate::keys::Keys;
use crate::layout;
use crate::typing::Output;

// zwp_text_input_v1 content purpose / hints
const PURPOSE_PASSWORD: u32 = 8;
const HINT_SENSITIVE: u32 = 0x40 | 0x80;

/// What the app needs to know after an input-method context event.
#[derive(Debug, PartialEq, Eq)]
pub enum Notice {
    Nothing,
    /// The field changed: forget the word being typed.
    WordReset,
    /// The field is (or isn't) a password or other sensitive field.
    Sensitive(bool),
    /// The text or cursor changed, and not because of what we sent: the user
    /// clicked elsewhere in the field, or the app changed it.
    MovedElsewhere,
    /// The field reported its text, changed only by what we sent if at all.
    Reported,
}

/// Whether a focused client still accepts input-method text.
///
/// Focus can leave a client's text field while its input-method context stays
/// active: a reset, then a new content type (Kickoff after Tab, or a hover
/// over its categories). Such a client drops commits without a word, so keys,
/// which follow focus like a real keyboard, are typed until its text changes.
/// See `Focus::replace_plan`.
#[derive(Debug, PartialEq, Eq)]
enum Replace {
    InputMethod,
    Keys,
    InsertOnly,
    Cancel,
}

/// What became of an output.
#[derive(Debug, PartialEq, Eq)]
pub enum Sent {
    Done,
    /// A replacement was dropped because the cursor had moved: the word it
    /// belonged to is gone from under the cursor.
    Cancelled,
}

/// Something we sent that the app hasn't reported yet.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Edit {
    /// Text committed at the cursor.
    Insert(String),
    /// `delete`, right before the cursor, replaced with `text`.
    Replace { delete: String, text: String },
    /// A plain Backspace with nothing selected: it deletes the character
    /// before the cursor, as far as we know until it's reported.
    Backspace,
    /// Text typed as keys: what the app makes of it can't be known.
    Keys,
}

/// The text before the cursor after some of the edits we sent.
struct Step {
    /// How many of `Focus::unanswered` that is.
    answered: usize,
    /// And the part that the next one, a replacement, deletes is gone too.
    deleted: bool,
    before: String,
    /// What we added to the last report, as far as it's still there.
    typed: String,
}

impl Step {
    /// How far the cursor moves from here to `later`, in UTF-16 units.
    fn distance(&self, later: &Step) -> isize {
        utf16_len(&later.before) - utf16_len(&self.before)
    }
}

/// How a report fits the edits we sent.
struct Answer {
    /// The `Step` that its text shows.
    answered: usize,
    deleted: bool,
    /// Where that step's cursor is in the text. `None` if the cursor is
    /// somewhere we didn't put it.
    cursor: Option<usize>,
}

fn utf16_len(text: &str) -> isize {
    text.chars().map(|c| c.len_utf16() as isize).sum()
}

/// The byte offset `distance` UTF-16 units after `from` in `text`, or before
/// it if negative. Stops at the ends of the text.
fn shift(text: &str, from: usize, distance: isize) -> Option<usize> {
    let (left, right) = text.split_at_checked(from)?;
    let passed = |chars: &mut dyn Iterator<Item = char>| {
        let mut units = 0;
        chars
            .take_while(|c| {
                units += c.len_utf16();
                units <= distance.unsigned_abs()
            })
            .map(char::len_utf8)
            .sum::<usize>()
    };
    Some(if distance < 0 { from - passed(&mut left.chars().rev()) } else { from + passed(&mut right.chars()) })
}

/// Whether two texts behind the cursor are the same as far as both go. One
/// that shows nothing there is only the same as another that shows nothing,
/// or with `lines`, as the end of a line: some apps report only the cursor's
/// line, and Firefox only sometimes.
fn same_after(a: &str, b: &str, lines: bool) -> bool {
    (a.starts_with(b) || b.starts_with(a)) && (a.is_empty() == b.is_empty() || lines && (a.starts_with('\n') || b.starts_with('\n')))
}

/// The same for two texts before the cursor.
fn same_before(a: &str, b: &str, lines: bool) -> bool {
    (a.ends_with(b) || b.ends_with(a)) && (a.is_empty() == b.is_empty() || lines && (a.ends_with('\n') || b.ends_with('\n')))
}

/// Firefox 162 reports twice about a replacement before it shows it: the
/// old text with the cursor behind the old word, and then that text with
/// the cursor further on, the line below, or the same report again. KWin
/// sends every report several times, so the last of these can't be seen.
#[derive(Default, PartialEq)]
enum Echo {
    #[default]
    Unseen,
    /// The first of the two came. The second can only be about our line
    /// or a few characters into another (see `second_report`).
    Half {
        /// An earlier report showed a line break after the word.
        saw_break: bool,
    },
    /// Both came. Until the next key, only a step of the pending edit
    /// can explain another report.
    Done,
}

#[derive(Default)]
struct Focus {
    seen_reset: bool,
    content: Option<(u32, u32)>,
    text: Option<String>,
    /// Byte offsets of the cursor and the selection's other end in `text`
    /// (equal when nothing is selected).
    cursor: usize,
    anchor: usize,
    /// The same two as they were reported. Firefox can report a cursor that
    /// is ahead of its text (see `replay_report`).
    reported: (u32, u32),
    /// The text as it was reported, if we put an emoji in it back together
    /// (see `split_scalar`).
    cut: Option<String>,
    /// It did so in this field.
    ahead: bool,
    /// How much the app has reported about a replacement that it hasn't
    /// shown yet (see `Echo`).
    echo: Echo,
    /// A duplicate after both old-word reports. Until commit_state it
    /// may still be a copy accompanying content_type.
    repeated_echo: bool,
    /// A report in this field lacked something we had sent before it.
    late: bool,
    use_keys: bool,
    /// Edits we sent that the app hasn't reported yet, oldest first. It
    /// may report several together, or report an edit in steps. Firefox
    /// sometimes reports one only when we send the next.
    unanswered: VecDeque<Edit>,
    /// How many of the last of them we sent since the last report.
    since_report: usize,
    /// The text and cursor of the last report, if it was ignored because it
    /// made no sense (see `surrounding_text`).
    ignored: Option<(String, u32)>,
    /// It is the line that the cursor runs into from ours, so that explains it.
    ran_on: bool,
    /// Keys we sent whose effect can't be known (Enter, an arrow, a
    /// shortcut or a Backspace over a selection), so a change may be the
    /// app reporting one. Some change nothing (Ctrl+C), so none of them
    /// count once the app reports text we sent after them.
    keys: u32,
    /// How many of `unanswered` we sent before the first of these keys.
    before_keys: usize,
    /// The text or cursor changed without our doing since we last typed.
    moved: bool,
    /// The field has reported text, so what is typed in it shows. A
    /// terminal never reports any (Konsole sends "" once), and a password at
    /// its sudo or ssh prompt looks like any other text, so nothing typed
    /// there is learned.
    shows_text: bool,
}

impl Focus {
    fn reset(&mut self) {
        self.seen_reset = true;
        self.repeated_echo = false;
        self.ignored = None;
        // Another field can report the same content type. Require fresh
        // evidence that it reports text before allowing learning there.
        self.shows_text = false;
    }

    fn content_type(&mut self, hint: u32, purpose: u32) {
        self.repeated_echo = false;
        if self.seen_reset && self.content.is_some_and(|c| c != (hint, purpose)) {
            // Another field: it has to show its own text.
            self.use_keys = true;
            self.shows_text = false;
        }
        self.content = Some((hint, purpose));
    }

    /// No further input since the app began reporting a single replacement.
    fn waiting_for_replacement(&self) -> bool {
        self.since_report == 0
            && self.keys == 0
            && self.echo != Echo::Unseen
            && self.unanswered.len() == 1
            && matches!(self.unanswered.front(), Some(Edit::Replace { .. }))
    }

    /// Whether a report says nothing new. Firefox repeats its last report
    /// before it reports what we typed, so a repeat is not that report. And
    /// halfway through a replacement it reports the same text with the
    /// cursor before the part it is about to delete. That exception ends
    /// after both old-word reports: another line can be identical.
    fn repeats(&self, text: &str, cursor: u32, anchor: u32) -> bool {
        if cursor == anchor && self.ignored.as_ref().is_some_and(|ignored| (ignored.0.as_str(), ignored.1) == (text, cursor)) {
            return true;
        }
        if self.cut.as_deref().or(self.text.as_deref()) != Some(text) {
            return false;
        }
        if self.reported == (cursor, anchor) {
            return true;
        }
        let (cursor, anchor) = (cursor as usize, anchor as usize);
        match self.unanswered.front() {
            Some(Edit::Replace { delete, .. }) => {
                !(self.echo == Echo::Done && self.waiting_for_replacement())
                    && cursor == anchor
                    && self.cursor == self.anchor
                    && cursor + delete.len() == self.cursor
                    && text.get(cursor..).is_some_and(|rest| rest.starts_with(delete.as_str()))
            }
            _ => false,
        }
    }

    /// The text before the cursor, starting from `before`, after each edit
    /// we sent. `false` if one of them can't be predicted: the steps end there.
    fn steps(&self, before: &str) -> (Vec<Step>, bool) {
        let mut steps = vec![Step { answered: 0, deleted: false, before: before.to_owned(), typed: String::new() }];
        for (i, edit) in self.unanswered.iter().enumerate() {
            let Step { before, typed, .. } = &steps[steps.len() - 1];
            let (mut before, mut typed) = (before.clone(), typed.clone());
            match edit {
                Edit::Keys => return (steps, false),
                Edit::Backspace => {
                    // A hypothesis only. If the editor deleted a whole
                    // grapheme or did something else, fall back as before.
                    if before.pop().is_none() {
                        return (steps, false);
                    }
                    typed.pop();
                }
                Edit::Insert(inserted) => {
                    before += inserted;
                    typed += inserted;
                }
                Edit::Replace { delete, text: inserted } => {
                    if !before.ends_with(delete.as_str()) {
                        return (steps, false);
                    }
                    before.truncate(before.len() - delete.len());
                    steps.push(Step { answered: i, deleted: true, before: before.clone(), typed: String::new() });
                    before += inserted;
                }
            }
            steps.push(Step { answered: i + 1, deleted: false, before, typed });
        }
        (steps, true)
    }

    /// Find a report among the steps that our edits take from the previous
    /// one. Comparing both sides of the cursor lets us distinguish a batch of
    /// repeated letters from one letter, and an echo at the wrong cursor from
    /// a normal echo.
    ///
    /// The cursor may be some steps ahead of the text: after each letter,
    /// Firefox 162 reports the text without it, but the cursor behind it (or
    /// at the end of that text, if it's shorter). It counts in UTF-16 units,
    /// so behind an "é" it's one character further in the old text, whatever
    /// that one's size. After a click its text is up to date.
    fn replay_report(&self, text: &str, cursor: usize, waiting: bool) -> Option<Answer> {
        if self.unanswered.is_empty() || self.cursor != self.anchor {
            return None;
        }
        // A shortcut such as Ctrl+C may leave the text unchanged. For
        // insertions, still check whether the full text matches exactly.
        if self.keys != 0 && !self.unanswered.iter().all(|edit| matches!(edit, Edit::Insert(_))) {
            return None;
        }
        let previous = self.text.as_deref()?;
        let (before, after) = previous.split_at_checked(self.cursor)?;
        // Firefox can first report the word being corrected at its end,
        // then the very same text with the cursor ahead by the full
        // insertion. Neither position includes the deletion yet. A click
        // after the correction shows the changed text instead.
        if self.ahead && self.ignored.is_none() && text == previous && self.correction_echo(before, cursor) {
            return Some(Answer { answered: 0, deleted: false, cursor: Some(self.cursor) });
        }
        let (steps, complete) = self.steps(before);
        let reported = text.strip_suffix(after);
        for (i, step) in steps.iter().enumerate() {
            // After both old-word reports, going back to the original
            // cursor is a move, even on a line with identical text.
            if waiting && self.echo == Echo::Done && i == 0 {
                continue;
            }
            if reported != Some(step.before.as_str()) {
                continue;
            }
            // The same text can be an answer to a key we can't predict.
            let unsure = i == 0 && (self.keys != 0 || matches!(self.unanswered.front(), Some(Edit::Keys)));
            let mut later = steps[i..].iter().skip(usize::from(unsure));
            let ours = later.any(|later| shift(text, step.before.len(), step.distance(later)) == Some(cursor));
            if ours || !unsure {
                let cursor = ours.then_some(step.before.len());
                return Some(Answer { answered: step.answered, deleted: step.deleted, cursor });
            }
        }
        if !complete {
            return None;
        }
        if self.keys == 0 {
            // LibreOffice Writer leaves out the spaces at the end of a paragraph:
            // "hello " is reported as "hello", and an "i" after it as "hello i".
            // Compare what we typed without the spaces around it. A Backspace
            // with nothing left to delete there deleted one we can't see.
            let shown = text
                .strip_prefix(previous)
                .filter(|_| after.is_empty() && cursor == text.len() && self.predictable_insert())
                .map(|shown| shown.trim_matches(' '))
                .filter(|shown| !shown.is_empty());
            for lines in [false, true] {
                for (i, step) in steps.iter().enumerate() {
                    let place = Self::clipped(text, cursor, &steps[i..], after, lines)
                        .or_else(|| (shown == Some(step.typed.trim_matches(' '))).then_some(cursor));
                    let Some(place) = place else { continue };
                    if waiting {
                        // Firefox may add or omit adjacent lines at a line
                        // break. Require the whole edited line to match.
                        let (left, right) = text.split_at_checked(place)?;
                        if i == 0
                            || left.rsplit('\n').next() != step.before.rsplit('\n').next()
                            || right.split('\n').next() != after.split('\n').next()
                        {
                            continue;
                        }
                    }
                    return Some(Answer { answered: step.answered, deleted: step.deleted, cursor: Some(place) });
                }
            }
        }
        // A surrounding-text window can shrink or grow at one edge. If
        // the other edge and the entire overlap match, the cursor belongs
        // at the end of the replayed insertion. Looking only at the letter
        // before the reported cursor can match an earlier word instead.
        // Require some context beyond the insertion, and keep the existing
        // fallback for replacements that may still arrive in steps.
        let Edit::Insert(last) = self.unanswered.back()? else { return None };
        let before = &steps[steps.len() - 1].before;
        let expected = if let Some(left) = reported
            && left.len().min(before.len()) > last.len()
            && (before.ends_with(left) || left.ends_with(before.as_str()))
        {
            left.len()
        } else if let Some(right) = text.strip_prefix(before.as_str())
            && before.len() > last.len()
            && (after.starts_with(right) || right.starts_with(after))
        {
            before.len()
        } else {
            return None;
        };
        Some(Answer { answered: self.unanswered.len(), deleted: false, cursor: (cursor == expected).then_some(cursor) })
    }

    /// A lone pending word correction, with the original word still
    /// present. Require the full distance, even at the end of the line.
    fn correction_echo(&self, before: &str, cursor: usize) -> bool {
        let Some(Edit::Replace { delete, text }) = self.unanswered.front() else { return false };
        self.unanswered.len() == 1
            && self.reported.0 as usize == self.cursor
            && !delete.trim().is_empty()
            && text.ends_with(' ')
            && before.ends_with(delete.as_str())
            && self
                .text
                .as_deref()
                .and_then(|line| line.get(self.cursor..cursor))
                .is_some_and(|passed| utf16_len(passed) == utf16_len(text))
    }

    /// Where the cursor of the first of `steps` is in `text`, if that shows
    /// this step through a window that moved: an app can report only the text
    /// around the cursor. An edit leaves the right side unchanged up to the
    /// shorter edge, and the left side has to be the step's. The reported
    /// cursor can be that of a later step.
    fn clipped(text: &str, cursor: usize, steps: &[Step], after: &str, lines: bool) -> Option<usize> {
        let step = &steps[0];
        let fits = |place: usize| {
            text.split_at_checked(place)
                .is_some_and(|(left, right)| same_before(left, &step.before, lines) && same_after(right, after, lines))
        };
        steps.iter().find_map(|later| {
            let distance = step.distance(later);
            // If that is behind the end of this text, the end was reported.
            let at_end = (cursor == text.len()).then(|| text.len().checked_sub(after.len())).flatten();
            [shift(text, cursor, -distance), at_end]
                .into_iter()
                .flatten()
                .find(|&place| fits(place) && shift(text, place, distance) == Some(cursor))
        })
    }

    /// Where our cursor is in a text that isn't what we expected, and how many
    /// of the last `sent` edits it doesn't show yet. If the field reports late
    /// and the last one isn't there, the cursor is ahead of the text.
    fn find_place(&self, text: &str, cursor: usize, sent: usize) -> (usize, usize) {
        let sent = if self.late { sent } else { 0 };
        let mut last = self.unanswered.iter().rev().take(sent).map_while(|edit| match edit {
            Edit::Insert(inserted) => Some(inserted.as_str()),
            _ => None,
        });
        let Some(inserted) = last.next().filter(|last| !text.get(..cursor).is_some_and(|left| left.ends_with(last))) else {
            return (cursor, 0);
        };
        let (count, units) = last.fold((1, utf16_len(inserted)), |(n, units), edit| (n + 1, units + utf16_len(edit)));
        // It can't be further than the end of the text.
        let place = if cursor == text.len() { None } else { shift(text, cursor, -units) };
        (place.unwrap_or(cursor), count)
    }

    /// Simple insertions, possibly after a Backspace. No unknown key
    /// effects, selection changes or replacements reported in stages.
    fn predictable_insert(&self) -> bool {
        self.keys == 0
            && self.cursor == self.anchor
            && matches!(self.unanswered.back(), Some(Edit::Insert(_)))
            && self.unanswered.iter().all(|edit| matches!(edit, Edit::Insert(_) | Edit::Backspace))
            // A Backspace can reach back past the start of the report.
            && self.with_unanswered().is_some()
    }

    /// Firefox 162 converts the two sides of its UTF-16 cursor separately
    /// (IMContextWrapper::OnRetrieveSurroundingNative). A cursor ahead of old
    /// text can split a surrogate pair into two U+FFFDs. Return the text with
    /// the old scalar restored, but only if the last edit puts the cursor
    /// right there and the text on both sides is what we expect.
    fn split_scalar(&self, text: &str, cursor: usize) -> Option<(String, Answer)> {
        let (left, right) = text.split_at_checked(cursor)?;
        let left = left.strip_suffix(char::REPLACEMENT_CHARACTER)?;
        let right = right.strip_prefix(char::REPLACEMENT_CHARACTER)?;
        let Edit::Insert(last) = self.unanswered.back()? else { return None };
        if self.keys != 0 || self.cursor != self.anchor {
            return None;
        }
        let after = self.text.as_deref()?.get(self.cursor..)?;
        let (passed, rest) = after.split_at(shift(after, 0, utf16_len(last) - 1)?);
        let scalar = rest.chars().next()?;
        let place = left.strip_suffix(passed)?.len();
        if scalar.len_utf16() != 2
            || utf16_len(passed) + 1 != utf16_len(last)
            || !same_after(right, rest.strip_prefix(scalar)?, true)
            || self.with_unanswered()?.strip_suffix(last.as_str())? != &left[..place]
        {
            return None;
        }
        let answer = Answer { answered: self.unanswered.len() - 1, deleted: false, cursor: Some(place) };
        Some((format!("{left}{scalar}{right}"), answer))
    }

    /// How many bytes to delete for `delete`, right before the cursor.
    ///
    /// GTK turns them into characters in the text that it got from the app.
    /// Firefox corrects the old text that it reported after an edit, without
    /// telling us, but not if the cursor in there was right (as recorded with
    /// Firefox 162 and GTK 3.24.52). Behind an "é" there, 3 bytes are only 2
    /// characters, so ask for as many as our characters take up there.
    fn delete_len(&self, delete: &str) -> usize {
        self.reported_len(delete).unwrap_or(delete.len())
    }

    /// The same, if the text has our cursor further on, and `delete.len()`
    /// would be wrong there.
    fn reported_len(&self, delete: &str) -> Option<usize> {
        let text = self.text.as_deref().filter(|_| self.ignored.is_none())?;
        let cursor = self.reported.0 as usize;
        let mut passed = text.get(self.cursor..cursor).unwrap_or_default().to_owned();
        if passed.is_empty() && cursor > self.cursor {
            // Firefox cut the character there in two, and we put it back
            // together (see `split_scalar`).
            let whole = (self.cursor..cursor).rev().find(|&at| text.is_char_boundary(at))?;
            passed = text[self.cursor..whole].to_owned();
            passed.push(char::REPLACEMENT_CHARACTER);
        }
        let before = self.before_cursor()?;
        if passed.is_empty() || utf16_len(&passed) != utf16_len(&self.with_unanswered()?) - utf16_len(before) {
            return None;
        }
        let text = before.to_owned() + &passed;
        let count = delete.chars().count();
        // It also counts each byte in the middle of the first character.
        let counted = text.len().checked_sub(delete.len()).map(|from| {
            let partial = (from..text.len()).take_while(|&at| !text.is_char_boundary(at)).count();
            partial + text[from + partial..].chars().count()
        });
        let start = text.char_indices().rev().nth(count.checked_sub(1)?)?.0;
        (counted != Some(count)).then_some(text.len() - start)
    }

    /// Whether the last report was about a line that we can't place.
    fn uncertain(&self) -> bool {
        self.ignored.is_some() && !self.ran_on
    }

    /// Whether `text` is the line that Firefox reports when some of the last
    /// `sent` edits take the cursor past the end of our line in the old text.
    /// Only several letters at once do: one gets it to the line break.
    fn runs_into(&self, text: &str, cursor: usize, sent: usize) -> bool {
        let Some(after) = self.text.as_deref().and_then(|t| t.get(self.cursor..)) else { return false };
        let Some(cursor) = text.get(..cursor).map(utf16_len) else { return false };
        let mut moved = 0;
        self.unanswered.iter().rev().take(sent).any(|edit| {
            if let Edit::Insert(inserted) | Edit::Replace { text: inserted, .. } = edit {
                moved += utf16_len(inserted);
            }
            // The line it got to, if that starts in the text we know.
            let passed = shift(after, 0, moved - 1).and_then(|end| after.get(..end)).unwrap_or_default();
            let known = passed.rfind('\n').map(|at| after.split_at(at + 1)).is_some_and(|(head, line)| {
                let at_end = cursor == utf16_len(text) && text == line;
                same_after(text, line, true) && (cursor == moved - utf16_len(head) || at_end)
            });
            // Only a single completion can justify inferring an unseen
            // line from its offset. A batch of individual letters can
            // span an unrelated cursor move. A correction can still be
            // waiting for its deletion. Neither proves where we are.
            known || sent == 1 && matches!(edit, Edit::Insert(_)) && cursor > 0 && cursor < moved - utf16_len(after)
        })
    }

    /// Returns whether the text or cursor changed without our doing.
    fn surrounding_text(&mut self, text: String, cursor: u32, anchor: u32) -> bool {
        if self.repeats(&text, cursor, anchor) {
            return false;
        }
        let (text, cut, split) = match self.split_scalar(&text, cursor as usize).filter(|_| cursor == anchor) {
            Some((whole, answer)) => (whole, Some(text), Some(answer)),
            None => (text, None, None),
        };
        let waiting = self.waiting_for_replacement();
        let since_report = std::mem::take(&mut self.since_report);
        if self.text.as_ref().is_some_and(|t| *t != text) {
            // The text changed, so a text field has focus again.
            self.use_keys = false;
        }
        // Not a repeat, so anything reported before changed. The first
        // report is how the field was when it got focus, not an answer.
        let changed = self.text.is_some();
        // Our cursor in this text, and the last edits that it doesn't show yet.
        let (mut place, mut pending) = (cursor as usize, 0);
        let ran_on = self.runs_into(&text, cursor as usize, since_report);
        let ours = if !changed {
            false
        } else if let Some(answer) = split.or_else(|| self.replay_report(&text, cursor as usize, waiting)) {
            // A different line can also match the intermediate state
            // with the old word deleted. Wait for the insertion before
            // exposing suggestions or letting punctuation take a space.
            if waiting && answer.deleted && answer.cursor.is_some() && cursor == anchor {
                self.echo = Echo::Done;
                self.ignored = Some((text, cursor));
                self.ran_on = false;
                return false;
            }
            self.answered(answer.answered);
            if answer.deleted
                && let Some(edit) = self.unanswered.front_mut()
                && let Edit::Replace { text: inserted, .. } = edit
            {
                // Only the deletion has landed. Keep the insertion pending.
                *edit = Edit::Insert(std::mem::take(inserted));
            }
            if answer.answered > 0 {
                self.keys = 0;
            }
            place = answer.cursor.unwrap_or(place);
            if self.unanswered.len() == 1 && matches!(self.unanswered.front(), Some(Edit::Replace { .. })) {
                // Only the replacement is left, and this text doesn't show it.
                self.echo = if self.echo == Echo::Unseen {
                    let saw_break = self.text.as_deref().and_then(|old| old.get(self.cursor..)).is_some_and(|rest| rest.contains('\n'));
                    Echo::Half { saw_break }
                } else {
                    Echo::Done
                };
            }
            self.ahead |= place != cursor as usize;
            self.late |= answer.cursor.is_some() && !self.unanswered.is_empty();
            self.ignored = None;
            answer.cursor.is_some()
        } else if self.ahead && since_report > 0 && self.keys == 0 && cursor == anchor && (self.ignored.is_none() || ran_on) {
            // Several letters at once can take the cursor past the end of the
            // line in the old text. Firefox then reports the next line. It
            // reports ours again with the next letter. A click isn't an
            // answer to something we sent.
            self.ran_on = ran_on;
            self.ignored = Some((text, cursor));
            if matches!(self.echo, Echo::Half { .. }) {
                self.echo = Echo::Done;
            }
            return false;
        } else {
            self.ignored = None;
            (place, pending) = self.find_place(&text, place, since_report);
            // replay_report already checked the deletion and insertion,
            // including clipped windows. Neither a common line prefix nor
            // a copy of the inserted word elsewhere proves this is our edit.
            if waiting && cursor == anchor && self.second_report(&text, place) {
                // Keep the original line for a late deletion or insertion.
                // The offset can explain a transient line but cannot prove
                // that the automatic space is still under the cursor.
                self.echo = Echo::Done;
                self.ignored = Some((text, cursor));
                return false;
            }
            !waiting && !self.predictable_insert() && self.accept_unknown(&text, place)
        };
        // A selection may have changed even when its cursor end stayed put.
        let elsewhere = changed && (!ours || cursor != anchor);
        if elsewhere {
            let pending = if cursor == anchor { pending } else { 0 };
            self.unanswered.drain(..self.unanswered.len().saturating_sub(pending));
            self.keys = 0;
        }
        self.moved |= elsewhere;
        self.shows_text |= !text.is_empty();
        self.reported = (cursor, anchor);
        (self.cursor, self.anchor) = if cursor == anchor { (place, place) } else { (cursor as usize, anchor as usize) };
        self.text = Some(text);
        self.cut = cut;
        elsewhere
    }

    /// Whether an unexplained report can be Firefox's second one about the
    /// replacement we sent (see `Echo`), if that is about another line: the
    /// one that the cursor runs into from the end of ours. It is less far in
    /// it than the new text is long.
    fn second_report(&mut self, text: &str, cursor: usize) -> bool {
        let Echo::Half { saw_break } = self.echo else { return false };
        let Some(Edit::Replace { text: inserted, .. }) = self.unanswered.front() else { return false };
        let Some(after) = self.text.as_deref().and_then(|t| t.get(self.cursor..)) else { return false };
        let rest = after.split('\n').next().unwrap_or_default();
        let Some(offset) = text.get(..cursor).map(utf16_len) else { return false };
        let next = utf16_len(inserted) - utf16_len(rest) - 1;
        if offset <= 0 || offset > next {
            return false;
        }
        // At the end of a field Firefox can repeat the first report.
        // A click near the start of another line can then be the first
        // change we see. Hide suggestions until a step confirms the edit
        // unless we saw the break or the visible tail predicts this offset.
        self.ran_on = saw_break || !rest.is_empty() && offset == next;
        true
    }

    /// A report that the edits we sent can't explain whole. Firefox can
    /// change the surrounding-text window mid-edit, and the effect of some
    /// keys can't be known. Returns whether it may still answer one of them.
    /// `place` is where the text has our cursor (see `find_place`).
    fn accept_unknown(&mut self, text: &str, place: usize) -> bool {
        let shown = text.get(..place).and_then(|before| {
            self.unanswered.iter().position(|edit| match edit {
                Edit::Insert(sent) | Edit::Replace { text: sent, .. } => before.ends_with(sent.as_str()),
                Edit::Backspace | Edit::Keys => false,
            })
        });
        match (shown, self.unanswered.front()) {
            (Some(i), _) => {
                self.answered(i + 1);
                self.keys = 0;
                true
            }
            (None, Some(Edit::Replace { .. })) => true,
            (None, Some(Edit::Backspace | Edit::Keys)) => {
                self.answered(1);
                true
            }
            (None, _) if self.keys > 0 => {
                self.keys -= 1;
                // What we sent before the key is in the text too.
                self.answered(self.before_keys);
                true
            }
            (None, _) => false,
        }
    }

    /// How to replace `delete`, which we just typed, with new text.
    ///
    /// If the cursor moved without our doing since we last typed, `delete`
    /// isn't before it any more, even if the text there happens to match (a
    /// space): deleting would remove text the user didn't type here. If we
    /// know what is before the cursor (see `expected_before`), delete
    /// through the input method only if it ends with `delete`, with nothing
    /// selected. If we don't (Konsole reports "" once; or a key or a
    /// replacement isn't reported yet), nothing suggests the cursor moved,
    /// so Backspaces it is, except for the space before punctuation in a
    /// field that shows its text: it can stay, and a Backspace there could
    /// land where a click moved the cursor.
    fn replace_plan(&self, delete: &str) -> Replace {
        // A report of a different line may be transient. Until it is
        // explained, the old position cannot authorize a deletion.
        let unconfirmed = self.ignored.is_some() && matches!(self.unanswered.front(), Some(Edit::Replace { .. }));
        if !self.moved && !self.uncertain() && !unconfirmed {
            match self.expected_before() {
                Some(before) if self.anchor == self.cursor && before.ends_with(delete) => return Replace::InputMethod,
                Some(_) => {}
                None if self.shows_text && delete.trim().is_empty() => {}
                None => return Replace::Keys,
            }
        }
        if delete.trim().is_empty() {
            // The space before punctuation: just add the mark.
            Replace::InsertOnly
        } else {
            Replace::Cancel
        }
    }

    /// The text before the cursor: what the field last reported, and what
    /// we committed since. Only for a field that shows its text: one that
    /// keeps it up to date also carries out requests to delete text, and
    /// one that doesn't (Konsole reports "" once) ignores them. Unknown
    /// while a key or a replacement we sent isn't reported yet.
    fn expected_before(&self) -> Option<String> {
        if !self.shows_text || self.keys > 0 {
            return None;
        }
        self.with_unanswered()
    }

    /// The text before the cursor in the field's last report, with the
    /// edits we sent since applied, unless one can't be known.
    fn with_unanswered(&self) -> Option<String> {
        let mut text = self.before_cursor()?.to_string();
        for edit in &self.unanswered {
            match edit {
                Edit::Insert(inserted) => text += inserted,
                Edit::Replace { delete, text: inserted } => {
                    text.truncate(text.strip_suffix(delete.as_str())?.len());
                    text += inserted;
                }
                // The fallback, Backspaces for the whole word, would take
                // this one to have worked too, without checking anything.
                Edit::Backspace => {
                    text.pop()?;
                }
                Edit::Keys => return None,
            }
        }
        Some(text)
    }

    /// The app has reported the first `count` edits we sent.
    fn answered(&mut self, count: usize) {
        self.unanswered.drain(..count.min(self.unanswered.len()));
        self.before_keys = self.before_keys.saturating_sub(count);
    }

    /// Note a key we sent whose effect can't be known.
    fn sent_key(&mut self) {
        if self.keys == 0 {
            self.before_keys = self.unanswered.len();
        }
        self.keys += 1;
    }

    /// Note an edit we sent, which the app will report.
    fn sent(&mut self, edit: Edit) {
        // A field that never answers (Konsole) needs no record.
        if self.unanswered.len() >= 64 {
            // Forget the old edits and their boundary together. If an
            // Enter or shortcut still awaits a report, keep the edits
            // after it so the next word can still be reconstructed.
            let discard = if self.keys > 0 && self.before_keys > 0 { self.before_keys } else { self.unanswered.len() };
            self.answered(discard);
            self.since_report = self.since_report.min(self.unanswered.len());
        }
        if matches!(edit, Edit::Replace { .. }) {
            self.echo = Echo::Unseen;
        }
        self.unanswered.push_back(edit);
        self.since_report += 1;
    }

    /// Whether the field shows `words` as the last words before the cursor
    /// (see `field_shows`), with the edits we sent since its last report,
    /// unless one can't be known. `reported`: the report just came, after
    /// everything asked about was typed, so it counts on its own too.
    fn shows_words(&self, words: &[&str], reported: bool) -> bool {
        let Some(before) = self.before_cursor() else { return false };
        self.with_unanswered().is_some_and(|expected| field_shows(before, &expected, words))
            || (reported && field_shows(before, before, words))
    }

    fn before_cursor(&self) -> Option<&str> {
        self.text.as_deref().and_then(|t| t.get(..self.cursor))
    }
}

/// Whether a field shows `words` (a word, or the word before it and the
/// word) as its last words: `before` is the text it reported before the
/// cursor, and `expected` that with what we sent since. Wait for the
/// complete word in the report, even if only its last letter is missing.
/// The start must also agree: an earlier copy of the word doesn't count.
pub fn field_shows(before: &str, expected: &str, words: &[&str]) -> bool {
    last_word_start(expected, words).is_some_and(|start| last_word_start(before, words) == Some(start))
}

/// Where the last of `words` starts, if they are the last words of `text`:
/// whole words, separated by whitespace, with nothing after the last one
/// but spaces, punctuation or digits (what ended it).
fn last_word_start(text: &str, words: &[&str]) -> Option<usize> {
    let wordy = |c: char| c.is_alphabetic() || c == '\'';
    let mut rest = text.trim_end_matches(|c: char| !wordy(c));
    let mut start = None;
    for (i, word) in words.iter().rev().enumerate() {
        if i > 0 {
            let spaced = rest.trim_end_matches(char::is_whitespace);
            if spaced.len() == rest.len() {
                return None;
            }
            rest = spaced;
        }
        let head = rest.strip_suffix(word).filter(|head| !word.is_empty() && !head.ends_with(wordy))?;
        start.get_or_insert(head.len());
        rest = head;
    }
    start
}

pub struct Sink {
    keys: Keys,
    context: Option<ZwpInputMethodContextV1>,
    /// Commits before KWin's first commit_state serial are dropped.
    serial: Option<u32>,
    focus: Focus,
}

impl Sink {
    pub fn new(keys: Keys) -> Self {
        Sink { keys, context: None, serial: None, focus: Focus::default() }
    }

    pub fn keys_available(&self) -> bool {
        self.keys.available()
    }

    /// Whether a text field has focus (as far as the input method knows).
    pub fn in_field(&self) -> bool {
        self.context.is_some()
    }

    /// Whether what is typed in the focused field may be learned: the field
    /// said what kind it is, so a password field would have said so, and it
    /// reports its text, which a terminal never does. Without KWin's virtual
    /// keyboard slot no field does either.
    pub fn field_learnable(&self) -> bool {
        self.context.is_some() && self.focus.content.is_some() && self.focus.shows_text
    }

    /// The editor may have reported a different line temporarily. Keep
    /// the word intact, but wait for a reliable position before using it.
    pub fn text_uncertain(&self) -> bool {
        self.focus.uncertain()
    }

    /// Whether the focused field shows `words` (a word, or a word and the
    /// one before it) as the last words before the cursor. A word is learned
    /// only once its field shows it, so a field that never does, such as a
    /// terminal behind a field that seemed to have focus, learns nothing.
    ///
    /// `reported`: the field just reported its text (see `Focus::shows_words`).
    pub fn shows_words(&self, words: &[&str], reported: bool) -> bool {
        self.context.is_some() && self.focus.shows_words(words, reported)
    }

    /// A text field got focus.
    pub fn activate(&mut self, context: ZwpInputMethodContextV1) {
        self.context = Some(context);
        self.serial = None;
        self.focus = Focus::default();
    }

    /// A text field lost focus. Returns whether it was the active one.
    pub fn deactivate(&mut self, context: &ZwpInputMethodContextV1) -> bool {
        let active = self.context.as_ref() == Some(context);
        if active {
            self.context = None;
            self.serial = None;
            self.focus = Focus::default();
        }
        context.destroy();
        active
    }

    /// An event on an input-method context.
    pub fn context_event(&mut self, context: &ZwpInputMethodContextV1, event: zwp_input_method_context_v1::Event) -> Notice {
        if self.context.as_ref() != Some(context) {
            return Notice::Nothing;
        }
        match event {
            zwp_input_method_context_v1::Event::CommitState { serial } => {
                self.serial = Some(serial);
                // KWin repeats surrounding_text with content_type. A
                // separate repeat can also be a click on another copy
                // of the line at exactly the reported offset.
                let f = &mut self.focus;
                if std::mem::take(&mut f.repeated_echo) && f.waiting_for_replacement() {
                    f.ignored = f.text.clone().map(|line| (line, f.reported.0));
                    f.ran_on = false;
                    return Notice::Reported;
                }
            }
            zwp_input_method_context_v1::Event::ContentType { hint, purpose } => {
                self.focus.content_type(hint, purpose);
                return Notice::Sensitive(purpose == PURPOSE_PASSWORD || hint & HINT_SENSITIVE != 0);
            }
            zwp_input_method_context_v1::Event::Reset => {
                self.focus.reset();
                return Notice::WordReset;
            }
            zwp_input_method_context_v1::Event::SurroundingText { text, cursor, anchor } => {
                let f = &mut self.focus;
                f.repeated_echo = false;
                if f.repeats(&text, cursor, anchor) {
                    f.repeated_echo =
                        f.echo == Echo::Done && f.ignored.is_none() && f.reported == (cursor, anchor) && f.waiting_for_replacement();
                    return Notice::Nothing;
                }
                return if f.surrounding_text(text, cursor, anchor) { Notice::MovedElsewhere } else { Notice::Reported };
            }
            _ => {}
        }
        Notice::Nothing
    }

    /// Send `output`. `Output::Learn` and `Output::LearnPair` are not for the sink and are ignored.
    pub fn send(&mut self, output: Output, keymap: Option<&mut SystemKeymap>) -> Sent {
        if matches!(output, Output::Learn(_) | Output::LearnPair(..)) {
            return Sent::Done;
        }
        // Decided before this output is counted as sent.
        let plan = match &output {
            Output::Replace { delete, .. } => Some(self.focus.replace_plan(delete)),
            _ => None,
        };
        self.focus.moved = false;
        match output {
            Output::Text(text) => self.type_text(&text, keymap),
            Output::Key { code, held } => {
                if code == layout::KEY_BACKSPACE && held.is_empty() && self.focus.shows_text && self.focus.cursor == self.focus.anchor {
                    self.focus.sent(Edit::Backspace);
                } else {
                    self.focus.sent_key();
                }
                self.keys.tap(code, &held);
            }
            Output::Replace { delete, text } => match (self.target(), plan) {
                (Some((context, serial)), Some(Replace::InputMethod)) => {
                    let len = self.focus.delete_len(&delete);
                    context.delete_surrounding_text(-(len as i32), len as u32);
                    context.commit_string(serial, text.clone());
                    self.focus.sent(Edit::Replace { delete, text });
                }
                (Some(_), Some(Replace::InsertOnly)) => self.type_text(&text, keymap),
                (Some(_), Some(Replace::Cancel)) => return Sent::Cancelled,
                // All as keys, so the Backspaces can't arrive after the text.
                _ => {
                    for _ in delete.chars() {
                        self.keys.tap(layout::KEY_BACKSPACE, &[]);
                    }
                    self.type_keys(&text, keymap);
                }
            },
            Output::Learn(_) | Output::LearnPair(..) => {}
        }
        Sent::Done
    }

    /// The context to commit to, unless typing keys is safer.
    fn target(&self) -> Option<(ZwpInputMethodContextV1, u32)> {
        match (&self.context, self.serial) {
            (Some(context), Some(serial)) if !self.focus.use_keys => Some((context.clone(), serial)),
            _ => None,
        }
    }

    fn type_text(&mut self, text: &str, keymap: Option<&mut SystemKeymap>) {
        if let Some((context, serial)) = self.target() {
            context.commit_string(serial, text.to_string());
            self.focus.sent(Edit::Insert(text.to_string()));
            return;
        }
        self.type_keys(text, keymap);
    }

    /// Type `text` as key presses on the system layout. The app may report
    /// them in one change or several: counted as one, any more look like
    /// changes we didn't make, which only ends the word.
    fn type_keys(&mut self, text: &str, keymap: Option<&mut SystemKeymap>) {
        let Some(km) = keymap else { return };
        self.focus.sent(Edit::Keys);
        let level3 = km.level3_code();
        for ch in text.chars() {
            let Some((strokes, _)) = km.plan_char(ch, false) else { continue };
            for stroke in strokes {
                let mut held = Vec::new();
                if stroke.shift {
                    held.push(keymap::shift_code());
                }
                if stroke.level3 {
                    held.extend(level3);
                }
                self.keys.tap(stroke.code, &held);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Edit, Focus, Replace, field_shows, last_word_start, utf16_len};

    fn insert(text: &str) -> Edit {
        Edit::Insert(text.into())
    }

    fn ends_with_words(text: &str, words: &[&str]) -> bool {
        last_word_start(text, words).is_some()
    }

    #[test]
    fn a_word_shows_when_it_is_the_last_before_the_cursor() {
        // Ended by a space, punctuation, a digit, or not yet ended.
        for before in ["hello", "hi hello", "hello ", "hello, ", "hello-", "hello5", "line\nhello\n"] {
            assert!(ends_with_words(before, &["hello"]), "{before:?}");
        }
        // Not the last word, part of a longer one, or missing.
        for before in ["", " ", "hello world", "shello", "hello's", "hell", "x"] {
            assert!(!ends_with_words(before, &["hello"]), "{before:?}");
        }
        assert!(ends_with_words("I'm don't ", &["don't"]));
        assert!(ends_with_words("café ", &["café"]));
        assert!(!ends_with_words("", &[""]));
    }

    #[test]
    fn a_pair_shows_when_only_a_space_is_between() {
        assert!(ends_with_words("how are", &["how", "are"]));
        assert!(ends_with_words("so how are ", &["how", "are"]));
        assert!(!ends_with_words("how, are", &["how", "are"]));
        assert!(!ends_with_words("howare", &["how", "are"]));
        assert!(!ends_with_words("show are", &["how", "are"]));
        assert!(!ends_with_words("are", &["how", "are"]));
        assert!(!ends_with_words("how are you", &["how", "are"]));
    }

    #[test]
    fn what_shows_is_the_text_before_the_cursor() {
        let mut f = Focus::default();
        assert!(!f.shows_words(&["hello"], false));
        f.surrounding_text("hello world".into(), 5, 5);
        assert!(f.shows_words(&["hello"], false));
        f.surrounding_text("hello world".into(), 11, 11);
        assert!(!f.shows_words(&["hello"], false));
    }

    #[test]
    fn a_prefix_waits_for_the_whole_word() {
        assert!(!field_shows("very muc", "very much", &["much"]));
        assert!(!field_shows("very muc", "very much", &["very", "much"]));
        assert!(!field_shows("ver", "very ", &["very"]));
        assert!(!field_shows("nic", "nice ", &["nice"]));
        assert!(!field_shows("h", "hello ", &["hello"]));
        assert!(!field_shows("hello ", "hello hello ", &["hello"]));
        assert!(field_shows("hello", "hello ", &["hello"]));
        assert!(field_shows("very much", "very much ", &["very", "much"]));
        // Typed entirely since the report: it may have gone elsewhere.
        assert!(!field_shows("so ", "so hello ", &["hello"]));
        assert!(!field_shows("", "hello", &["hello"]));
        assert!(!field_shows("good ", "good night ", &["good", "night"]));
        // Glued to what was there.
        assert!(!field_shows("much", "muchnice ", &["nice"]));
        // A correction must be confirmed in its final spelling.
        assert!(!field_shows("don", "don't ", &["don't"]));
        assert!(!field_shows("dont", "don't ", &["don't"]));
        assert!(field_shows("don't", "don't ", &["don't"]));
    }

    #[test]
    fn a_report_and_what_it_has_yet_to_show() {
        let mut f = Focus::default();
        f.surrounding_text("thank you very much\n".into(), 20, 20); // when it got focus
        for letter in ["v", "e"] {
            f.sent(insert(letter));
        }
        // The report of the "v" comes after the "e" was sent.
        assert!(!f.surrounding_text("v".into(), 1, 1));
        f.sent(insert("r"));
        assert!(!f.surrounding_text("ve".into(), 2, 2));
        assert!(!f.shows_words(&["ver"], false));
        // Something whose result we can't know: wait for the report.
        f.sent(Edit::Keys);
        assert!(!f.shows_words(&["ver"], false));
        assert!(!f.surrounding_text("ver".into(), 3, 3));
        assert!(!f.shows_words(&["ver"], false));
        assert!(!f.surrounding_text("ver ".into(), 4, 4));
        assert!(f.shows_words(&["ver"], false));
        // A report that comes after the word counts on its own.
        f.sent(insert("x"));
        assert!(!f.shows_words(&["ver"], false));
        assert!(f.shows_words(&["ver"], true));
    }

    const TEXT: (u32, u32) = (0, 0);
    const OTHER: (u32, u32) = (0, 3);

    #[test]
    fn a_new_field_uses_the_input_method() {
        let mut f = Focus::default();
        f.content_type(TEXT.0, TEXT.1);
        f.surrounding_text("".into(), 0, 0);
        assert!(!f.use_keys);
    }

    #[test]
    fn reset_then_new_content_type_switches_to_keys() {
        let mut f = Focus::default();
        f.content_type(TEXT.0, TEXT.1);
        f.reset();
        f.content_type(OTHER.0, OTHER.1);
        assert!(f.use_keys);
    }

    #[test]
    fn same_content_type_after_reset_keeps_the_input_method() {
        let mut f = Focus::default();
        f.content_type(TEXT.0, TEXT.1);
        f.reset();
        f.content_type(TEXT.0, TEXT.1);
        assert!(!f.use_keys);
    }

    #[test]
    fn deleting_needs_the_text_before_the_cursor() {
        let mut f = Focus::default();
        assert_eq!(f.expected_before(), None);
        f.surrounding_text("".into(), 0, 0); // Konsole
        assert_eq!(f.expected_before(), None);
        f.surrounding_text("hello there".into(), 6, 6);
        assert_eq!(f.expected_before().as_deref(), Some("hello "));
        f.surrounding_text("hello there".into(), 5, 5);
        assert_eq!(f.expected_before().as_deref(), Some("hello"));
        // What we committed since, as far as we know it.
        f.sent(insert(" x"));
        assert_eq!(f.expected_before().as_deref(), Some("hello x"));
        f.sent(Edit::Keys);
        assert_eq!(f.expected_before(), None);
        // A cursor past the end, or inside a character, is ignored.
        f.surrounding_text("é".into(), 1, 1);
        assert_eq!(f.expected_before(), None);
    }

    #[test]
    fn only_changes_we_did_not_send_count_as_moved_elsewhere() {
        let mut f = Focus::default();
        assert!(!f.surrounding_text("ab".into(), 2, 2)); // first report
        assert!(!f.surrounding_text("ab".into(), 2, 2)); // unchanged
        f.sent(insert("c"));
        assert!(!f.surrounding_text("abc".into(), 3, 3)); // the app echoing our commit
        assert!(f.surrounding_text("abc".into(), 0, 0)); // a click moved the cursor
        assert!(f.surrounding_text("xabc".into(), 1, 1)); // the app edited the text
    }

    #[test]
    fn coalesced_letters_are_answered_together() {
        let mut f = Focus::default();
        f.surrounding_text("i".into(), 1, 1);
        f.sent(insert("l"));
        f.sent(insert("l"));
        assert!(!f.surrounding_text("ill".into(), 3, 3));
        assert!(f.unanswered.is_empty());
        assert_eq!(f.replace_plan("ill"), Replace::InputMethod);
    }

    #[test]
    fn repeated_letters_can_still_be_answered_one_at_a_time() {
        let mut f = Focus::default();
        f.surrounding_text("i".into(), 1, 1);
        f.sent(insert("l"));
        f.sent(insert("l"));
        assert!(!f.surrounding_text("il".into(), 2, 2));
        assert_eq!(f.unanswered.len(), 1);
        assert!(!f.surrounding_text("ill".into(), 3, 3));
        assert!(f.unanswered.is_empty());
    }

    #[test]
    fn a_matching_letter_at_another_cursor_is_still_a_move() {
        let mut f = Focus::default();
        f.surrounding_text("local he!".into(), 8, 8);
        f.sent(insert("l"));
        assert!(f.surrounding_text("local hel!".into(), 5, 5));
        assert!(f.unanswered.is_empty());
    }

    #[test]
    fn a_combined_backspace_and_letter_cannot_correct_the_previous_word() {
        let mut f = Focus::default();
        f.surrounding_text("still ilx".into(), 9, 9);
        f.sent(Edit::Backspace);
        f.sent(insert("l"));
        // Both positions end in "ill", but the user clicked after "still".
        assert!(f.surrounding_text("still ill".into(), 5, 5));
        assert_eq!(f.replace_plan("ill"), Replace::Cancel);
    }

    #[test]
    fn a_changing_left_edge_does_not_disguise_a_move_to_another_word() {
        for (old, new, earlier, end) in
            [("prefix still il", "still ill", 5, 9), ("still il", "prefix still ill", 12, 16), ("é still il!", "still ill!", 5, 9)]
        {
            for pos in [earlier, end] {
                let mut f = Focus::default();
                let start = old.trim_end_matches('!').len() as u32;
                f.surrounding_text(old.into(), start, start);
                f.sent(insert("l"));
                assert_eq!(f.surrounding_text(new.into(), pos, pos), pos != end);
                assert_eq!(f.replace_plan("ill"), if pos == end { Replace::InputMethod } else { Replace::Cancel });
            }
        }
    }

    #[test]
    fn changing_the_right_edge_still_checks_the_cursor() {
        for new in ["still ill", "still ill later on"] {
            for pos in [5, 9] {
                let mut f = Focus::default();
                f.surrounding_text("still il later".into(), 8, 8);
                f.sent(insert("l"));
                assert_eq!(f.surrounding_text(new.into(), pos, pos), pos != 9);
                assert!(f.unanswered.is_empty());
            }
        }
    }

    #[test]
    fn moving_a_fixed_window_cannot_retarget_a_correction() {
        for backspace in [false, true] {
            let mut f = Focus::default();
            let old = if backspace { "56789 still ilx" } else { "456789 still il" };
            f.surrounding_text(format!("{old} before bedtime"), 15, 15);
            if backspace {
                f.sent(Edit::Backspace);
            }
            f.sent(insert("l"));
            // Same byte position and matching suffix, different word.
            assert!(f.surrounding_text("123456789 still ill before bed".into(), 15, 15));
            assert_eq!(f.replace_plan("ill"), Replace::Cancel);
        }
    }

    #[test]
    fn matching_right_context_alone_is_not_enough() {
        let mut f = Focus::default();
        f.surrounding_text("456789 still il ill ill".into(), 15, 15);
        f.sent(insert("l"));
        // Even the eight bytes after the cursor match exactly.
        assert!(f.surrounding_text("123456789 still ill ill".into(), 15, 15));
        assert_eq!(f.replace_plan("ill"), Replace::Cancel);
    }

    #[test]
    fn a_recentered_report_can_acknowledge_one_or_both_letters() {
        for split in [false, true] {
            let mut f = Focus::default();
            f.surrounding_text("prefix still i later".into(), 14, 14);
            f.sent(insert("l"));
            f.sent(insert("l"));
            if split {
                assert!(!f.surrounding_text("fix still il late".into(), 12, 12));
                assert_eq!(f.unanswered.len(), 1);
            }
            assert!(!f.surrounding_text("still ill later on".into(), 9, 9));
            assert!(f.unanswered.is_empty());
            assert_eq!(f.replace_plan("ill"), Replace::InputMethod);
        }
    }

    /// Firefox 162 after we commit `text` in a field: the old text, and the
    /// cursor in UTF-16 units behind the new one, or at the end of the old.
    fn firefox(f: &mut Focus, left: &mut String, right: &str, text: &str) -> bool {
        let old = format!("{left}{right}");
        left.push_str(text);
        f.sent(insert(text));
        let units: Vec<_> = old.encode_utf16().collect();
        let (before, after) = units.split_at(left.encode_utf16().count().min(units.len()));
        let mut reported = String::from_utf16_lossy(before);
        let cursor = reported.len() as u32;
        reported.push_str(&String::from_utf16_lossy(after));
        f.surrounding_text(reported, cursor, cursor)
    }

    /// A text field in Firefox 162 (with GTK 3.24.52), as recorded.
    struct Firefox {
        left: String,
        right: &'static str,
        /// The text and cursor that GTK has.
        gtk: (String, u32),
    }

    impl Firefox {
        fn new(f: &mut Focus, left: &str, right: &'static str) -> Self {
            let mut firefox = Firefox { left: left.into(), right, gtk: Default::default() };
            firefox.gtk = Self::line(&firefox.units(), utf16_len(left) as usize);
            f.surrounding_text(firefox.gtk.0.clone(), firefox.gtk.1, firefox.gtk.1);
            firefox
        }

        fn units(&self) -> Vec<u16> {
            format!("{}{}", self.left, self.right).encode_utf16().collect()
        }

        /// What it tells GTK: only the cursor's line.
        fn line(units: &[u16], cursor: usize) -> (String, u32) {
            let newline = |c: &u16| *c == u16::from(b'\n');
            let start = units[..cursor.saturating_sub(1)].iter().rposition(newline).map_or(0, |at| at + 1);
            let end = units[cursor..].iter().position(newline).map_or(units.len(), |at| cursor + at);
            let [left, right] = [&units[start..cursor], &units[cursor..end]].map(String::from_utf16_lossy);
            let cursor = left.len() as u32;
            (left + &right, cursor)
        }

        /// Type `text`. We get a report of the old text, with the cursor
        /// behind the new one. If that is past the end, we get what GTK had
        /// before, and GTK gets the new text without our hearing of it.
        fn types(&mut self, f: &mut Focus, text: &str) -> bool {
            f.sent(insert(text));
            let old = self.units();
            self.left += text;
            let cursor = utf16_len(&self.left) as usize;
            let ahead = cursor <= old.len();
            if ahead {
                self.gtk = Self::line(&old, cursor);
            }
            let moved = f.surrounding_text(self.gtk.0.clone(), self.gtk.1, self.gtk.1);
            if !ahead {
                self.gtk = Self::line(&self.units(), cursor);
            }
            moved
        }

        /// How many characters it deletes for that many bytes. Each byte in
        /// the middle of the first one counts, too.
        fn deletes(&self, bytes: usize) -> usize {
            let end = self.gtk.1 as usize;
            let mut at = end - bytes;
            let mut count = 0;
            while at < end {
                at += self.gtk.0[..end].get(at..).and_then(|rest| rest.chars().next()).map_or(1, char::len_utf8);
                count += 1;
            }
            count
        }
    }

    /// What follows the cursor in the next two tests.
    #[rustfmt::skip]
    const AFTER: [&str; 18] = [
        "", ")", "”", "é cd", " next", "🙂 cd", "🙂🙂 next", "\n", "\n\n", "\nnext", "\n\nnext", "\nab", "\na\nb\nc",
        ")\nnext", "”\nnext", " \nnext", "é\n\nnext", "🙂\nnext",
    ];

    #[test]
    fn the_next_line_keeps_the_word() {
        for right in AFTER {
            for left in ["ab ", "", "line\nab "] {
                let mut f = Focus::default();
                let mut firefox = Firefox::new(&mut f, left, right);
                for typed in ["h", "e", "l", "lo ", "there ", "w", "orld ", "a", "great "] {
                    let moved = firefox.types(&mut f, typed);
                    let case = format!("{typed:?} in {:?}, before {right:?}", firefox.left);
                    assert!(!moved && !f.uncertain(), "{case}");
                    if let Some(before) = f.expected_before() {
                        assert!(before.ends_with(firefox.left.rsplit('\n').next().unwrap()), "{case}");
                    }
                }
            }
        }
    }

    #[test]
    fn firefox_deletes_the_word() {
        for right in AFTER {
            for left in ["ab ", "“", "é ", "line\nab "] {
                for word in ["ill", "café", "él"] {
                    let mut f = Focus::default();
                    let mut firefox = Firefox::new(&mut f, left, right);
                    for letter in word.chars() {
                        firefox.types(&mut f, &letter.to_string());
                    }
                    assert_eq!(f.replace_plan(word), Replace::InputMethod);
                    let deleted = firefox.deletes(f.delete_len(word));
                    assert_eq!(deleted, word.chars().count(), "{word:?} after {left:?}, before {right:?}");
                }
            }
        }
        // An app that reports everything we typed counts the word itself.
        let mut f = Focus::default();
        f.surrounding_text("“”".into(), 3, 3);
        for (letter, text) in [("é", "“é”"), ("l", "“él”")] {
            f.sent(insert(letter));
            let cursor = (text.len() - 3) as u32;
            assert!(!f.surrounding_text(text.into(), cursor, cursor));
        }
        assert_eq!(f.delete_len("él"), 3);
    }

    #[test]
    fn typing_immediately_before_a_supplementary_character() {
        for right in ["🙂", "🧑‍💻 next", "𐐀 test"] {
            let mut f = Focus::default();
            let mut left = String::from("ab ");
            f.surrounding_text(format!("{left}{right}"), 3, 3);
            for ch in ["i", "l", "l"] {
                assert!(!firefox(&mut f, &mut left, right, ch));
                assert_eq!(f.expected_before().as_deref(), Some(left.as_str()));
            }
            assert_eq!(f.replace_plan("ill"), Replace::InputMethod);
            // A real click has up-to-date text and still cancels.
            assert!(f.surrounding_text(format!("{left}{right}"), 2, 2));
            assert_eq!(f.replace_plan("ill"), Replace::Cancel);
        }
    }

    #[test]
    fn two_replacement_characters_alone_do_not_prove_a_split() {
        for (previous, reported, cursor, anchor, typed) in [
            ("ab c next", "ab �� next", 6, 6, "i"),
            ("ab 🙂 next", "ax �� next", 6, 6, "i"),
            ("ab 🙂 next", "ab �� new", 6, 6, "i"),
            ("ab 🙂 next", "ab �� next", 6, 3, "i"),
            ("ab 🙂 next", "ab �� next", 6, 6, "it"),
            ("ab 🙂 next", "ab �� next", 3, 3, "i"),
        ] {
            let mut f = Focus::default();
            f.surrounding_text(previous.into(), 3, 3);
            f.sent(insert(typed));
            assert!(f.surrounding_text(reported.into(), cursor, anchor));
            assert_eq!(f.replace_plan(typed), Replace::Cancel);
        }
    }

    #[test]
    fn a_cursor_ahead_of_its_text_is_not_a_move() {
        for right in [" cd ef", "\n", "", "l", "é cd", "\nAn example"] {
            for typed in ["ill", "élé", "l🙂l", "lll"] {
                let mut f = Focus::default();
                let mut left = String::from("ab still ");
                f.surrounding_text(format!("{left}{right}"), 9, 9);
                for ch in typed.chars() {
                    assert!(!firefox(&mut f, &mut left, right, &ch.to_string()), "{typed} before {right}");
                }
                assert!(!firefox(&mut f, &mut left, right, "egally "));
                assert!(!firefox(&mut f, &mut left, right, "a"));
                assert_eq!(f.expected_before().as_deref(), Some(left.as_str()), "{typed} before {right}");
                assert_eq!(f.replace_plan("egally a"), Replace::InputMethod);
                // After a click, the text is up to date.
                assert!(f.surrounding_text(format!("{left}{right}"), 8, 8));
                assert_eq!(f.replace_plan("a"), Replace::Cancel);
                // And typing goes on from there.
                let (mut left, right) = (left[..8].to_owned(), format!("{}{right}", &left[8..]));
                for ch in ["i", "l", "l"] {
                    assert!(!firefox(&mut f, &mut left, &right, ch));
                    f.moved = false;
                }
                assert_eq!(f.replace_plan("ill"), Replace::InputMethod);
            }
        }
    }

    #[test]
    fn a_window_can_move_with_the_cursor_ahead() {
        // As recorded: the right edge gives way while the line grows.
        let mut f = Focus::default();
        f.surrounding_text("\nAn example sentence".into(), 0, 0);
        for (letter, text, cursor) in [
            (" ", "\nAn example sentenc", 1),
            ("i", " \nAn example sente", 2),
            ("l", " i\nAn example sent", 3),
            ("l", " il\nAn example sen", 4),
        ] {
            f.sent(insert(letter));
            assert!(!f.surrounding_text(text.into(), cursor, cursor), "{letter}");
        }
        assert_eq!(f.replace_plan("ill"), Replace::InputMethod);
        // The left edge too, with a correction sent before the last report.
        let mut f = Focus::default();
        f.surrounding_text("keep il later on".into(), 7, 7);
        f.sent(insert("l"));
        assert!(!f.surrounding_text("eep il later".into(), 7, 7));
        f.sent(Edit::Replace { delete: "ill".into(), text: "I'll ".into() });
        assert!(!f.surrounding_text("ep ill later".into(), 8, 8));
        f.sent(insert("a"));
        assert!(!f.surrounding_text(" I'll  late".into(), 7, 7));
        assert_eq!(f.expected_before().as_deref(), Some(" I'll a"));
    }

    #[test]
    fn a_text_we_did_not_expect_still_shows_where_the_cursor_is() {
        // Enter starts a new line, and the field reports from there on. The
        // word after it must not lose its first letters.
        let mut f = Focus::default();
        f.surrounding_text("stil\nlater".into(), 4, 4);
        f.sent(insert("l"));
        assert!(!f.surrounding_text("stil\nlater".into(), 5, 5));
        f.sent_key();
        f.sent(insert("i"));
        assert!(!f.surrounding_text("\nlater".into(), 1, 1));
        for (letter, text, cursor) in [("l", "i\nlater", 2), ("l", "il\nlater", 3)] {
            f.sent(insert(letter));
            assert!(!f.surrounding_text(text.into(), cursor, cursor));
        }
        assert_eq!(f.replace_plan("ill"), Replace::InputMethod);
        // On an empty line, Firefox 162 first reports the line above, up to the
        // cursor, and then this one and the next.
        let mut f = Focus::default();
        f.surrounding_text("An example. \n".into(), 13, 13);
        for (letter, text, cursor) in [("i", "\nlater", 1), ("l", "i\nlater", 2), ("l", "il\nlater", 3)] {
            f.sent(insert(letter));
            assert!(!f.surrounding_text(text.into(), cursor, cursor), "{letter}");
        }
        assert_eq!(f.replace_plan("ill"), Replace::InputMethod);
        // The page changed the text. One odd report can be Firefox's, but two
        // can't, and then typing goes on from there.
        let mut f = Focus::default();
        f.surrounding_text("teh later".into(), 4, 4);
        for (letter, text, cursor, elsewhere) in [
            ("a", "teh later", 5, false),
            ("b", "the new alater", 10, false),
            ("c", "the new ablater", 11, true),
            ("d", "the new abclater", 12, false),
            ("e", "the new abcdlater", 13, false),
        ] {
            f.sent(insert(letter));
            assert_eq!(f.surrounding_text(text.into(), cursor, cursor), elsewhere, "{letter}");
            assert!(!f.surrounding_text(text.into(), cursor, cursor), "{letter} again");
        }
    }

    #[test]
    fn spaces_left_out_at_the_end_are_not_a_move() {
        // LibreOffice Writer reports "hello " as "hello".
        let bk = || Edit::Backspace;
        for (edits, report) in [
            (vec![insert("k")], "hello k"),
            (vec![insert(" "), insert("k")], "hello  k"),
            (vec![bk(), insert("s")], "hellos"),
            (vec![insert("k"), bk(), insert("n")], "hello n"),
            (vec![insert("there ")], "hello there"),
        ] {
            let mut f = Focus::default();
            f.surrounding_text("hello".into(), 5, 5);
            for edit in edits {
                f.sent(edit);
            }
            let end = report.len() as u32;
            assert!(!f.surrounding_text(report.into(), end, end), "{report}");
            assert!(f.unanswered.is_empty());
        }
        // Not if the cursor isn't behind what we typed, or the text differs.
        for (report, cursor) in [("hello k", 5), ("hello ok", 8), ("hello k", 6), ("help k", 6)] {
            let mut f = Focus::default();
            f.surrounding_text("hello".into(), 5, 5);
            f.sent(insert("k"));
            assert!(f.surrounding_text(report.into(), cursor, cursor), "{report} at {cursor}");
        }
    }

    #[test]
    fn a_backspace_past_the_start_of_the_report_is_not_a_move() {
        let mut f = Focus::default();
        f.surrounding_text("later".into(), 0, 0);
        f.sent(Edit::Backspace);
        f.sent(insert("l"));
        // The line joined the one above.
        assert!(!f.surrounding_text("firstllater".into(), 6, 6));
    }

    #[test]
    fn a_word_at_the_end_of_another_line_is_not_the_one_typed() {
        // Kate reports only the cursor's line.
        for (old, pos, new) in [("a still il", 10, "ill will"), ("a still il later", 10, "ill")] {
            let mut f = Focus::default();
            f.surrounding_text(old.into(), pos, pos);
            f.sent(insert("l"));
            assert!(f.surrounding_text(new.into(), 3, 3), "{new}");
            assert_eq!(f.replace_plan("ill"), Replace::Cancel);
        }
    }

    #[test]
    fn moving_both_edges_can_preserve_the_current_word() {
        let mut f = Focus::default();
        f.surrounding_text("é still il later".into(), 11, 11);
        f.sent(insert("l"));
        assert!(!f.surrounding_text("still ill later today".into(), 9, 9));
        assert_eq!(f.replace_plan("ill"), Replace::InputMethod);
    }

    #[test]
    fn a_clipped_report_can_acknowledge_a_backspace_and_letter_together() {
        for pos in [5, 9] {
            let mut f = Focus::default();
            f.surrounding_text("prefix still ilx".into(), 16, 16);
            f.sent(Edit::Backspace);
            f.sent(insert("l"));
            assert_eq!(f.surrounding_text("still ill".into(), pos, pos), pos != 9);
            assert_eq!(f.replace_plan("ill"), if pos == 9 { Replace::InputMethod } else { Replace::Cancel });
        }
    }

    #[test]
    fn backspace_and_letter_at_the_expected_cursor_still_allow_correction() {
        for split in [false, true] {
            let mut f = Focus::default();
            f.surrounding_text("still ilx".into(), 9, 9);
            f.sent(Edit::Backspace);
            f.sent(insert("l"));
            if split {
                assert!(!f.surrounding_text("still il".into(), 8, 8));
            }
            assert!(!f.surrounding_text("still ill".into(), 9, 9));
            assert_eq!(f.replace_plan("ill"), Replace::InputMethod);
        }
    }

    #[test]
    fn a_correction_after_an_unreported_backspace_uses_the_input_method() {
        let mut f = Focus::default();
        // Firefox on Fedora, one report behind: "x", Backspace, "l", then
        // the correction, whose last state comes after the next key only.
        f.surrounding_text("still ilx".into(), 9, 9);
        f.sent(Edit::Backspace);
        f.sent(insert("l"));
        assert_eq!(f.expected_before().as_deref(), Some("still ill"));
        assert_eq!(f.replace_plan("ill"), Replace::InputMethod);
        f.sent(Edit::Replace { delete: "ill".into(), text: "I'll ".into() });
        assert!(!f.surrounding_text("still ill".into(), 9, 9));
        assert_eq!(f.replace_plan(" "), Replace::InputMethod);
        // Nothing left to delete: no guess.
        let mut f = Focus::default();
        f.surrounding_text("a".into(), 1, 1);
        f.sent(Edit::Backspace);
        f.sent(Edit::Backspace);
        assert_eq!(f.expected_before(), None);
    }

    #[test]
    fn reported_backspace_handles_multibyte_text_and_a_trailing_suffix() {
        let mut f = Focus::default();
        f.surrounding_text("aé!".into(), 3, 3);
        f.sent(Edit::Backspace);
        f.sent(insert("b"));
        assert!(!f.surrounding_text("ab!".into(), 2, 2));
        assert!(f.unanswered.is_empty());
    }

    #[test]
    fn a_no_op_shortcut_does_not_hide_a_move_after_a_letter() {
        for pos in [5, 7] {
            let mut f = Focus::default();
            f.surrounding_text("local ".into(), 6, 6);
            f.keys = 1;
            f.sent(insert("l"));
            assert_eq!(f.surrounding_text("local l".into(), pos, pos), pos != 7);
            assert!(f.unanswered.is_empty() && f.keys == 0);
        }
    }

    #[test]
    fn firefox_repeats_the_old_word_with_the_full_insertion_offset() {
        for right in [" next", "école", "🙂 next"] {
            let mut f = Focus::default();
            let mut firefox = Firefox::new(&mut f, "ab ", right);
            for letter in ["i", "l", "l"] {
                assert!(!firefox.types(&mut f, letter));
            }
            f.sent(Edit::Replace { delete: "ill".into(), text: "I'll ".into() });
            let old = format!("ab ill{right}");
            assert!(!f.surrounding_text(old.clone(), 6, 6));
            let ahead = if right.starts_with('🙂') {
                13
            } else if right.starts_with('é') {
                12
            } else {
                11
            };
            assert!(!f.surrounding_text(old, ahead, ahead));
            assert_eq!(f.expected_before().as_deref(), Some("ab I'll "));
            assert_eq!(f.replace_plan(" "), Replace::InputMethod);
            assert_eq!(f.delete_len(" "), 1);
            assert!(f.surrounding_text(format!("ab I'll {right}"), 2, 2));
            assert_eq!(f.replace_plan(" "), Replace::InsertOnly);
        }
    }

    #[test]
    fn a_click_on_another_line_after_a_correction_is_a_move() {
        // Text behind the cursor: the second report has the cursor further
        // on. At the end of the text: the first one comes again, which
        // can't be seen. A line below: that line is reported.
        for (right, second, click) in [(" next", ("ab ill next", 11), 1), ("", ("ab ill", 6), 6), ("", ("Next line", 4), 1)] {
            let mut f = Focus::default();
            let mut firefox = Firefox::new(&mut f, "ab ", right);
            for letter in ["i", "l", "l"] {
                assert!(!firefox.types(&mut f, letter));
            }
            f.sent(Edit::Replace { delete: "ill".into(), text: "I'll ".into() });
            assert!(!f.surrounding_text(format!("ab ill{right}"), 6, 6));
            assert!(!f.surrounding_text(second.0.into(), second.1, second.1), "{second:?}");
            assert!(!f.moved);
            // A click in "Max is here", the line above.
            assert!(f.surrounding_text("Max is here".into(), click, click), "{second:?}");
            assert!(f.moved);
            assert!(f.unanswered.is_empty());
        }
    }

    #[test]
    fn matching_part_of_another_line_cannot_retarget_a_correction() {
        for (left, other, clicked) in [
            ("", "I feel ill today", 10),
            ("- ", "- ill today", 5),
            ("- ", "- ill next week", 5),
            ("- ", "- ill next", 5),
            ("- ", "- ill next", 2),
            ("ab ", "Max I'll go", 9),
            ("ab ", "ab Max is here", 4),
            ("x ", "ab x I'll  next", 10),
        ] {
            let mut f = Focus::default();
            let mut firefox = Firefox::new(&mut f, left, " next");
            for letter in ["i", "l", "l"] {
                assert!(!firefox.types(&mut f, letter));
            }
            f.sent(Edit::Replace { delete: "ill".into(), text: "I'll ".into() });
            let old = format!("{left}ill next");
            let end = old.len() as u32;
            for cursor in [end - 5, end] {
                assert!(!f.surrounding_text(old.clone(), cursor, cursor));
            }
            assert!(f.surrounding_text(other.into(), clicked, clicked), "{other:?}");
            assert!(f.unanswered.is_empty());
            assert_eq!(f.replace_plan(" "), Replace::InsertOnly);
        }
    }

    #[test]
    fn an_ambiguous_second_report_cannot_authorize_a_deletion() {
        let mut f = Focus::default();
        let mut firefox = Firefox::new(&mut f, "ab ", "");
        for letter in ["i", "l", "l"] {
            assert!(!firefox.types(&mut f, letter));
        }
        f.sent(Edit::Replace { delete: "ill".into(), text: "I'll ".into() });
        assert!(!f.surrounding_text("ab ill".into(), 6, 6));
        assert!(!f.surrounding_text("ill here".into(), 3, 3));
        assert!(f.uncertain());
        assert_eq!(f.replace_plan(" "), Replace::InsertOnly);
        assert!(!f.surrounding_text("ab I'll ".into(), 8, 8));
        assert_eq!(f.replace_plan(" "), Replace::InputMethod);
    }

    #[test]
    fn the_line_below_can_still_keep_suggestions() {
        for (right, old, offset) in [("\nNext line", "ab ill", 4), ("\n\nNext line", "ab ill", 3), (")\nNext line", "ab ill)", 3)] {
            let mut f = Focus::default();
            let mut firefox = Firefox::new(&mut f, "ab ", right);
            for letter in ["i", "l", "l"] {
                assert!(!firefox.types(&mut f, letter));
            }
            f.sent(Edit::Replace { delete: "ill".into(), text: "I'll ".into() });
            assert!(!f.surrounding_text(old.into(), 6, 6));
            assert!(!f.surrounding_text("Next line".into(), offset, offset));
            assert!(!f.uncertain(), "{right:?}");
            assert_eq!(f.replace_plan(" "), Replace::InsertOnly);
        }
    }

    #[test]
    fn late_reports_of_a_correction_are_not_a_move() {
        // After the line below, Firefox sometimes still reports the steps.
        let mut f = Focus::default();
        let mut firefox = Firefox::new(&mut f, "ab ", "");
        for letter in ["i", "l", "l"] {
            assert!(!firefox.types(&mut f, letter));
        }
        f.sent(Edit::Replace { delete: "ill".into(), text: "I'll ".into() });
        assert!(!f.surrounding_text("ab ill".into(), 6, 6));
        assert!(!f.surrounding_text("Next line".into(), 4, 4));
        assert!(!f.surrounding_text("ab ".into(), 3, 3));
        assert!(f.uncertain());
        assert_eq!(f.replace_plan(" "), Replace::InsertOnly);
        assert!(!f.surrounding_text("ab I'll ".into(), 8, 8));
        assert!(!f.uncertain());
        assert!(!f.moved);
        assert_eq!(f.replace_plan(" "), Replace::InputMethod);
    }

    #[test]
    fn the_report_after_the_next_key_is_not_a_move() {
        let mut f = Focus::default();
        let mut firefox = Firefox::new(&mut f, "ab ", "");
        for letter in ["i", "l", "l"] {
            assert!(!firefox.types(&mut f, letter));
        }
        f.sent(Edit::Replace { delete: "ill".into(), text: "I'll ".into() });
        assert!(!f.surrounding_text("ab ill".into(), 6, 6));
        assert!(!f.surrounding_text("Next line".into(), 4, 4));
        f.sent(insert("be "));
        assert!(!f.surrounding_text("ab I'll \nNext line".into(), 11, 11));
        assert!(!f.moved);
    }

    #[test]
    fn moving_during_a_replacement_cannot_backspace_elsewhere() {
        for split in [false, true] {
            let mut f = Focus::default();
            f.surrounding_text("keep ill".into(), 8, 8);
            f.sent(Edit::Replace { delete: "ill".into(), text: "I'll ".into() });
            if split {
                assert!(!f.surrounding_text("keep ".into(), 5, 5));
            }
            assert!(f.surrounding_text("keep I'll ".into(), 4, 4));
            assert_eq!(f.replace_plan(" "), Replace::InsertOnly);
            assert!(f.unanswered.is_empty());
        }
    }

    #[test]
    fn a_space_is_never_deleted_blindly() {
        let mut f = Focus::default();
        f.surrounding_text("keep ill".into(), 8, 8);
        f.sent(Edit::Replace { delete: "ill".into(), text: "I'll ".into() });
        // A report in another text window, with the cursor after "keep":
        // it can't be replayed, so it passes for a step of the replacement.
        assert!(!f.surrounding_text("other line\nkeep I'll ".into(), 15, 15));
        // What is before the cursor is unknown, so the period only adds itself.
        assert_eq!(f.replace_plan(" "), Replace::InsertOnly);
    }

    #[test]
    fn split_replacement_with_the_right_cursor_still_takes_the_space() {
        let mut f = Focus::default();
        f.surrounding_text("é ill!".into(), 6, 6);
        f.sent(Edit::Replace { delete: "ill".into(), text: "I'll ".into() });
        assert!(!f.surrounding_text("é !".into(), 3, 3));
        assert!(!f.surrounding_text("é I'll !".into(), 8, 8));
        assert_eq!(f.replace_plan(" "), Replace::InputMethod);
    }

    #[test]
    fn a_repeated_report_is_not_the_report_of_what_we_typed() {
        let mut f = Focus::default();
        f.surrounding_text("thank you ver".into(), 13, 13);
        f.sent(insert("a"));
        // Firefox repeats its last report, then reports the "a".
        assert!(!f.surrounding_text("thank you ver".into(), 13, 13));
        assert_eq!(f.unanswered.len(), 1);
        assert!(!f.surrounding_text("thank you vera".into(), 14, 14));
        assert!(f.unanswered.is_empty() && !f.moved);
        // A click elsewhere after that still counts.
        assert!(f.surrounding_text("thank you vera".into(), 0, 0));
    }

    #[test]
    fn a_report_that_comes_after_the_next_send_is_still_ours() {
        let mut f = Focus::default();
        f.surrounding_text("ver".into(), 3, 3);
        // "y " from a suggestion, then "m", before the app reported the first.
        f.sent(insert("y "));
        f.sent(insert("m"));
        assert!(!f.surrounding_text("very ".into(), 5, 5));
        assert!(!f.surrounding_text("very m".into(), 6, 6));
        assert!(!f.moved);
        // Both answered: a click elsewhere counts again.
        assert!(f.surrounding_text("very m".into(), 2, 2));
    }

    #[test]
    fn a_key_may_change_the_text_once() {
        let mut f = Focus::default();
        f.surrounding_text("hel".into(), 3, 3);
        // Backspace, then "p" before the app reported the Backspace.
        f.keys = 1;
        f.sent(insert("p"));
        assert!(!f.surrounding_text("he".into(), 2, 2));
        assert!(!f.surrounding_text("hep".into(), 3, 3));
        assert!(f.surrounding_text("hep".into(), 0, 0));
    }

    #[test]
    fn a_key_cannot_drain_the_queue_that_replaced_its_own() {
        let mut f = Focus::default();
        f.surrounding_text(String::new(), 0, 0);
        for _ in 0..60 {
            f.sent(insert("a"));
        }
        f.sent_key(); // Enter
        for _ in 0..4 {
            f.sent(insert("b"));
        }
        assert_eq!(f.unanswered.len(), 64);
        f.sent(insert("c"));
        // The first report answers Enter. All five letters typed after
        // Enter still belong to the next line.
        let line = format!("{}\n", "a".repeat(60));
        assert!(!f.surrounding_text(line.clone(), 61, 61));
        assert_eq!(f.unanswered.len(), 5);
        assert_eq!(f.expected_before(), Some(format!("{line}bbbbc")));
        assert!(!f.surrounding_text(format!("{line}bbbbc"), 66, 66));
        assert!(f.unanswered.is_empty());
    }

    #[test]
    fn separate_letters_cannot_identify_an_unseen_line_by_distance() {
        let mut f = Focus::default();
        f.surrounding_text("ab )".into(), 3, 3);
        f.sent(insert("i"));
        f.surrounding_text("ab )".into(), 4, 4);
        for ch in ["s", " ", "i", "l", "l"] {
            f.sent(insert(ch));
        }
        assert!(!f.surrounding_text("Max is here".into(), 3, 3));
        assert!(f.uncertain());
        assert_eq!(f.replace_plan("ill"), Replace::Cancel);
        assert!(!f.surrounding_text("ab is ill)".into(), 9, 9));
        assert!(!f.uncertain());
        assert_eq!(f.replace_plan("ill"), Replace::InputMethod);
    }

    #[test]
    fn an_unexpected_line_cannot_authorize_a_replacement() {
        let mut f = Focus::default();
        f.surrounding_text("ab  next".into(), 3, 3);
        f.sent(insert("i"));
        f.surrounding_text("ab  next".into(), 4, 4);
        f.sent(insert("l"));
        f.surrounding_text("ab i next".into(), 5, 5);
        f.sent(insert("l"));
        for _ in 0..2 {
            assert!(!f.surrounding_text("Please send today".into(), 11, 11));
            assert_eq!(f.replace_plan("ill"), Replace::Cancel);
            assert_eq!(f.replace_plan(" "), Replace::InsertOnly);
        }
        // A transient report can still be followed by the right line.
        assert!(!f.surrounding_text("ab ill next".into(), 6, 6));
        assert_eq!(f.replace_plan("ill"), Replace::InputMethod);
        assert!(f.ignored.is_none());
    }

    #[test]
    fn a_key_is_answered_before_the_text_after_it() {
        let mut f = Focus::default();
        f.surrounding_text("hi".into(), 2, 2);
        // Enter, then "d", reported late: first the new line, then the "d".
        f.keys = 1;
        f.sent(insert("d"));
        assert!(!f.surrounding_text("".into(), 0, 0));
        assert!(!f.surrounding_text("d".into(), 1, 1));
        assert!(f.unanswered.is_empty() && f.keys == 0);
        // Ctrl+C changes nothing: the report of the "a" after it answers both.
        f.keys = 1;
        f.sent(insert("a"));
        assert!(!f.surrounding_text("da".into(), 2, 2));
        assert!(f.unanswered.is_empty() && f.keys == 0);
        // So a click elsewhere after that still counts.
        assert!(f.surrounding_text("da".into(), 0, 0));
    }

    #[test]
    fn keys_reported_after_the_last_of_them_are_still_ours() {
        let mut f = Focus::default();
        f.surrounding_text("helping".into(), 7, 7);
        // A held Backspace: three repeats before the app reports the first.
        f.keys = 3;
        assert!(!f.surrounding_text("helpin".into(), 6, 6));
        assert!(!f.surrounding_text("helpi".into(), 5, 5));
        assert!(!f.surrounding_text("help".into(), 4, 4));
        assert!(f.surrounding_text("help".into(), 0, 0));
    }

    #[test]
    fn a_click_shows_none_of_what_we_sent() {
        let mut f = Focus::default();
        // Firefox on Fedora: the "l" isn't reported yet when the user clicks.
        f.surrounding_text(" hea he".into(), 7, 7);
        f.sent(insert("l"));
        assert!(f.surrounding_text("thank you".into(), 0, 0));
        assert!(f.unanswered.is_empty());
    }

    #[test]
    fn a_word_after_a_period_after_a_suggestion_is_kept() {
        let mut f = Focus::default();
        f.surrounding_text("still I'll ".into(), 11, 11);
        f.sent(Edit::Replace { delete: " ".into(), text: ".".into() });
        // Firefox on Fedora: the last report again, then the cursor before
        // the space it deletes, and the result only after " " and "k".
        assert!(!f.surrounding_text("still I'll ".into(), 11, 11));
        f.sent(insert(" "));
        assert!(!f.surrounding_text("still I'll ".into(), 10, 10));
        assert_eq!(f.expected_before().as_deref(), Some("still I'll. "));
        f.sent(insert("k"));
        assert!(!f.surrounding_text("still I'll. ".into(), 12, 12));
        assert_eq!(f.unanswered, [insert("k")]);
        assert!(!f.moved);
        // With no replacement pending, the same report is a click.
        let mut f = Focus::default();
        f.surrounding_text("still I'll ".into(), 11, 11);
        assert!(f.surrounding_text("still I'll ".into(), 10, 10));
        // So is one at any other place while one is pending.
        let mut f = Focus::default();
        f.surrounding_text("still I'll ".into(), 11, 11);
        f.sent(Edit::Replace { delete: " ".into(), text: ".".into() });
        assert!(f.surrounding_text("still I'll ".into(), 5, 5));
    }

    #[test]
    fn a_replacement_is_reported_in_steps() {
        let mut f = Focus::default();
        f.surrounding_text("don".into(), 3, 3);
        f.sent(insert("t"));
        f.sent(Edit::Replace { delete: "dont".into(), text: "don't ".into() });
        assert!(!f.surrounding_text("dont".into(), 4, 4));
        f.sent(insert("k"));
        // Firefox, halfway through the replacement.
        assert!(!f.surrounding_text("thank you\ndont".into(), 10, 10));
        assert!(!f.surrounding_text("don't k".into(), 7, 7));
        assert!(f.unanswered.is_empty() && !f.moved);
    }

    #[test]
    fn selecting_a_prefix_ends_the_current_completion() {
        let mut f = Focus::default();
        f.surrounding_text("hel".into(), 3, 3);
        assert!(f.surrounding_text("hel".into(), 3, 0));
        assert!(!f.surrounding_text("hel".into(), 3, 0));
        assert!(f.surrounding_text("hel".into(), 3, 3));
    }

    #[test]
    fn a_reset_needs_new_text_even_if_the_field_type_did_not_change() {
        let mut f = Focus::default();
        f.content_type(TEXT.0, TEXT.1);
        f.surrounding_text("old".into(), 3, 3);
        f.reset();
        f.content_type(TEXT.0, TEXT.1);
        f.surrounding_text("".into(), 0, 0);
        assert!(!f.shows_text);
        f.surrounding_text("a".into(), 1, 1);
        assert!(f.shows_text);
    }

    #[test]
    fn replacing_deletes_only_what_is_still_before_the_cursor() {
        let mut f = Focus::default();
        // No report from the app yet: Backspaces.
        assert_eq!(f.replace_plan(" "), Replace::Keys);
        f.surrounding_text("hello ".into(), 6, 6);
        assert_eq!(f.replace_plan(" "), Replace::InputMethod);
        // Our last edit not reported back yet: it is before the cursor.
        f.sent(insert(" "));
        assert_eq!(f.replace_plan(" "), Replace::InputMethod);
        // After a key that isn't reported yet, we can't know: a word goes
        // with Backspaces, but a space before punctuation is never deleted
        // blindly in a field that shows its text.
        f.keys = 1;
        assert_eq!(f.replace_plan("hello "), Replace::Keys);
        assert_eq!(f.replace_plan(" "), Replace::InsertOnly);
        f.keys = 0;
        // The cursor moved to the start: add the mark, delete nothing.
        f.surrounding_text("hello ".into(), 0, 0);
        assert_eq!(f.replace_plan(" "), Replace::InsertOnly);
        // A word replacement there is dropped.
        f.surrounding_text("dont ".into(), 0, 0);
        assert_eq!(f.replace_plan("dont"), Replace::Cancel);
        // Text selected: deleting before the cursor isn't what was typed.
        f.surrounding_text("hello ".into(), 6, 0);
        assert_eq!(f.replace_plan(" "), Replace::InsertOnly);
    }

    #[test]
    fn a_moved_cursor_never_deletes_even_after_a_matching_space() {
        let mut f = Focus::default();
        f.surrounding_text("keep this hello ".into(), 16, 16);
        // A click right after "keep ": a space before the cursor again.
        assert!(f.surrounding_text("keep this hello ".into(), 5, 5));
        assert_eq!(f.replace_plan(" "), Replace::InsertOnly);
        // Typing there makes it ours again.
        f.moved = false;
        f.sent(insert("x"));
        f.surrounding_text("keep xthis hello ".into(), 6, 6);
        assert_eq!(f.replace_plan("x"), Replace::InputMethod);
    }

    #[test]
    fn konsole_keeps_the_backspace_fallback() {
        let mut f = Focus::default();
        f.surrounding_text("".into(), 0, 0); // reported once, never again
        // We typed the word and its space.
        f.sent(insert("hello"));
        f.sent(insert(" "));
        assert_eq!(f.replace_plan(" "), Replace::Keys);
    }

    #[test]
    fn only_a_field_that_reports_its_text_shows_it() {
        let mut f = Focus::default();
        f.content_type(TEXT.0, TEXT.1);
        f.surrounding_text("".into(), 0, 0); // Konsole, and any empty field
        assert!(!f.shows_text);
        f.surrounding_text("h".into(), 1, 1);
        assert!(f.shows_text);
        f.surrounding_text("".into(), 0, 0); // emptied: still the same field
        assert!(f.shows_text);
        // Another field in the same context, such as a terminal panel.
        f.reset();
        f.content_type(OTHER.0, OTHER.1);
        assert!(!f.shows_text);
    }

    #[test]
    fn changed_text_returns_to_the_input_method() {
        let mut f = Focus::default();
        f.content_type(TEXT.0, TEXT.1);
        f.surrounding_text("ab".into(), 2, 2);
        f.reset();
        f.content_type(OTHER.0, OTHER.1);
        f.surrounding_text("ab".into(), 2, 2); // unchanged: still keys
        assert!(f.use_keys);
        f.surrounding_text("abc".into(), 3, 3);
        assert!(!f.use_keys);
    }
}
