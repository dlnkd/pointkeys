//! Word suggestions ranked by frequency, boosted by words you use, and
//! next-word suggestions after a finished word, boosted by the pairs you type.
//! While you type the word after a finished one, completions that are likely
//! next words come first.
//!
//! Only words already in the dictionary are learned, so nothing you type
//! outside it (names, passwords, ...) is ever written to disk.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

/// A suggestion is shown only if clicking it saves at least this many clicks
/// over typing the rest of the word and a space. One shows every completion
/// ("help" after "hel" saves one: "p" and space); it hides only the word
/// already typed.
const MIN_CLICKS_SAVED: usize = 1;

/// The words of `words.txt`, in the order of their keys (see `key_chars`).
/// There are 36,000, so they share one string: as strings of their own they
/// take three times the memory.
#[derive(Default)]
struct Words {
    /// The display form of each word, e.g. "don't", "I'm", "John", one after another.
    forms: String,
    entries: Vec<Word>,
}

struct Word {
    /// Where its form ends in `Words::forms`. It starts where the one before ends.
    end: u32,
    base: f32,
}

impl Words {
    fn parse(text: &str) -> Words {
        let mut list: Vec<(&str, f32)> = text
            .lines()
            .filter_map(|line| {
                let (form, count) = line.split_once(' ')?;
                let count: f32 = count.trim().parse().ok()?;
                Some((form, count.max(1.0).ln()))
            })
            .collect();
        list.sort_by_cached_key(|(form, _)| key_of(form));
        let mut words =
            Words { forms: String::with_capacity(list.iter().map(|(form, _)| form.len()).sum()), entries: Vec::with_capacity(list.len()) };
        for (form, base) in list {
            words.forms.push_str(form);
            words.entries.push(Word { end: words.forms.len() as u32, base });
        }
        words
    }

    fn form(&self, i: usize) -> &str {
        let start = if i == 0 { 0 } else { self.entries[i - 1].end };
        &self.forms[start as usize..self.entries[i].end as usize]
    }

    /// The first word whose key isn't before `key`: where the words that
    /// start with `key` are, if there are any.
    fn position(&self, key: &str) -> usize {
        let (mut low, mut high) = (0, self.entries.len());
        while low < high {
            let middle = low.midpoint(high);
            if key_chars(self.form(middle)).lt(key.chars()) { low = middle + 1 } else { high = middle }
        }
        low
    }

    /// The first word spelled like `word` without apostrophes: "im" -> "I'm".
    fn find_key(&self, word: &str) -> Option<usize> {
        let key = key_of(word);
        let i = self.position(&key);
        (i < self.entries.len() && key_chars(self.form(i)).eq(key.chars())).then_some(i)
    }

    /// The entry for `word`, ignoring case.
    fn find(&self, word: &str) -> Option<usize> {
        let key = key_of(word);
        (self.position(&key)..self.entries.len())
            .take_while(|&i| key_chars(self.form(i)).eq(key.chars()))
            .find(|&i| self.form(i) == word || self.form(i).to_lowercase() == word.to_lowercase())
    }
}

/// A word that often comes next, from `next.txt`. Both words are indexes into `Words`.
struct Next {
    after: u32,
    word: u32,
    base: f32,
}

/// Where the predictor's files are.
pub struct Paths {
    /// Dictionary with frequencies (`words.txt`).
    pub words: Option<PathBuf>,
    /// Common next words (`next.txt`).
    pub next: Option<PathBuf>,
    /// Words you used (`learned.txt`).
    pub learned: PathBuf,
    /// Word pairs you used (`learned_next.txt`).
    pub learned_next: PathBuf,
}

pub struct Predictor {
    words: Words,
    /// Sorted by the word they come after.
    next: Vec<Next>,
    learned: HashMap<String, u32>,
    /// Word -> words you typed after it -> count, in dictionary spelling.
    learned_next: HashMap<String, HashMap<String, u32>>,
    /// Rank with what was learned (off: the built-in dictionary alone).
    use_learned: bool,
    paths: Paths,
    dirty: bool,
}

/// The key of a word, which typed prefixes are matched against: lowercase,
/// apostrophes removed.
fn key_chars(word: &str) -> impl Iterator<Item = char> {
    word.chars().filter(|c| *c != '\'').flat_map(char::to_lowercase)
}

fn key_of(word: &str) -> String {
    key_chars(word).collect()
}

/// Give freed memory back to the system. glibc would otherwise keep what
/// reading the word lists took for later.
pub fn release_free_memory() {
    #[cfg(target_env = "gnu")]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: glibc's own function, safe to call at any time from any thread.
        unsafe { malloc_trim(0) };
    }
}

impl Predictor {
    /// Reads what was learned. Suggestions also need `load_dictionary`.
    pub fn new(paths: Paths) -> Self {
        let learned = fs::read_to_string(&paths.learned)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let (word, count) = line.split_once(' ')?;
                Some((word.to_string(), count.trim().parse().ok()?))
            })
            .collect();

        let mut learned_next: HashMap<String, HashMap<String, u32>> = HashMap::new();
        for line in fs::read_to_string(&paths.learned_next).unwrap_or_default().lines() {
            let mut fields = line.split(' ');
            if let (Some(a), Some(b), Some(count)) = (fields.next(), fields.next(), fields.next())
                && let Ok(count) = count.trim().parse()
            {
                learned_next.entry(a.to_string()).or_default().insert(b.to_string(), count);
            }
        }

        Predictor { words: Words::default(), next: Vec::new(), learned, learned_next, use_learned: true, paths, dirty: false }
    }

    /// Read `words.txt` and `next.txt`, unless they are already loaded.
    pub fn load_dictionary(&mut self) {
        if !self.words.entries.is_empty() {
            return;
        }
        let text = self.paths.words.as_ref().and_then(|path| fs::read_to_string(path).ok());
        self.words = Words::parse(&text.unwrap_or_default());
        if self.words.entries.is_empty() {
            eprintln!("pointkeys: no words.txt found; suggestions disabled");
        }
        self.load_next();
        release_free_memory();
    }

    /// Free the word lists while suggestions are off. What was learned stays,
    /// so it can still be saved or forgotten.
    pub fn unload_dictionary(&mut self) {
        self.words = Words::default();
        self.next = Vec::new();
        release_free_memory();
    }

    /// Read `next.txt`: "how to:8957 many:4371 ...".
    fn load_next(&mut self) {
        let Some(text) = self.paths.next.as_ref().and_then(|path| fs::read_to_string(path).ok()) else { return };
        for line in text.lines() {
            let mut fields = line.split(' ');
            let Some(first) = fields.next().and_then(|w| self.words.find(w)) else { continue };
            self.next.extend(fields.filter_map(|field| {
                let (word, count) = field.rsplit_once(':')?;
                let count: f32 = count.parse().ok()?;
                Some(Next { after: first as u32, word: self.words.find(word)? as u32, base: count.max(1.0).ln() })
            }));
        }
        self.next.sort_by_key(|next| next.after);
        self.next.shrink_to_fit();
    }

    /// Rank with learned words and pairs (on), or with the built-in
    /// dictionary alone (off). What was learned stays either way.
    pub fn set_use_learned(&mut self, on: bool) {
        self.use_learned = on;
    }

    fn score(&self, i: usize) -> f32 {
        let used = if self.use_learned { self.learned.get(self.words.form(i)).copied().unwrap_or(0) as f32 } else { 0.0 };
        self.words.entries[i].base + 4.0 * (1.0 + used).ln()
    }

    /// Up to `limit` completions of `typed`, best first, matching its case.
    /// After the finished word `previous`, words likely to follow it come
    /// first (best next word first), then the rest by frequency.
    pub fn suggest(&self, typed: &str, previous: Option<&str>, limit: usize) -> Vec<String> {
        let key = key_of(typed);
        if key.is_empty() {
            return Vec::new();
        }
        let next = previous.map(|previous| self.next_scores(previous)).unwrap_or_default();
        let starts_with_key = |i: &usize| {
            let mut chars = key_chars(self.words.form(*i));
            key.chars().all(|c| chars.next() == Some(c))
        };
        let mut matches: Vec<(String, Option<f32>, f32)> = (self.words.position(&key)..self.words.entries.len())
            .take_while(starts_with_key)
            .map(|i| (match_case(typed, self.words.form(i)), next.get(&i).copied(), self.score(i)))
            .filter(|(shown, _, _)| clicks_saved(typed, shown) >= MIN_CLICKS_SAVED)
            .collect();
        // None sorts below Some, so likely next words come first.
        matches.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then(b.2.total_cmp(&a.2)));
        matches.truncate(limit);
        matches.into_iter().map(|(shown, _, _)| shown).collect()
    }

    /// Suggestions for `typed` in `previous.len()` fixed slots. A word already
    /// shown keeps its slot while it is still a suggestion, so a target the
    /// pointer is heading for doesn't move; freed slots take the best new
    /// words. Pass empty slots to start a new word.
    /// `previous_word` is the finished word before `typed`, if any.
    pub fn arrange(&self, typed: &str, previous_word: Option<&str>, previous: &[Option<String>]) -> Vec<Option<String>> {
        keep_slots(previous, self.suggest(typed, previous_word, usize::MAX))
    }

    /// Up to `limit` words to suggest after the finished word `previous`,
    /// best first: common next words, boosted by the ones you type after it.
    pub fn next_words(&self, previous: &str, limit: usize) -> Vec<String> {
        let mut ranked: Vec<(usize, f32)> = self.next_scores(previous).into_iter().collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        ranked.into_iter().take(limit).map(|(i, _)| self.words.form(i).to_string()).collect()
    }

    /// Words likely to follow `previous` (index into `words` -> score):
    /// common next words, boosted by the ones you type after it.
    fn next_scores(&self, previous: &str) -> HashMap<usize, f32> {
        let mut scores: HashMap<usize, f32> = HashMap::new();
        let Some(prev) = self.words.find(previous).or_else(|| self.words.find_key(previous)) else { return scores };
        let start = self.next.partition_point(|next| next.after < prev as u32);
        for next in self.next[start..].iter().take_while(|next| next.after == prev as u32) {
            scores.insert(next.word as usize, next.base);
        }
        let learned = if self.use_learned { self.learned_next.get(self.words.form(prev)) } else { None };
        for (word, &count) in learned.into_iter().flatten() {
            if let Some(i) = self.words.find(word) {
                *scores.entry(i).or_insert(0.0) += 4.0 * (1.0 + count as f32).ln();
            }
        }
        scores
    }

    /// Note that `word` was used, if it is a dictionary word.
    pub fn learn(&mut self, word: &str) {
        if let Some(i) = self.words.find(word) {
            *self.learned.entry(self.words.form(i).to_string()).or_insert(0) += 1;
            self.dirty = true;
        }
    }

    /// Note that `word` was typed right after `previous`, if both are
    /// dictionary words.
    pub fn learn_pair(&mut self, previous: &str, word: &str) {
        if let (Some(a), Some(b)) = (self.words.find(previous), self.words.find(word)) {
            let (a, b) = (self.words.form(a).to_string(), self.words.form(b).to_string());
            *self.learned_next.entry(a).or_default().entry(b).or_insert(0) += 1;
            self.dirty = true;
        }
    }

    /// Forget every learned word and pair, and write the empty lists now, so
    /// nothing learned survives on disk or in a later save.
    ///
    /// If a file can't be written, the error names it. The lists stay
    /// empty in memory, and the next save tries again.
    pub fn forget(&mut self) -> Result<(), String> {
        self.learned.clear();
        self.learned_next.clear();
        self.dirty = true;
        self.write()?;
        self.dirty = false;
        Ok(())
    }

    pub fn save(&mut self) {
        if self.dirty && self.write().is_ok() {
            self.dirty = false;
        }
    }

    fn write(&self) -> Result<(), String> {
        if let Some(dir) = self.paths.learned.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let mut rows: Vec<_> = self.learned.iter().collect();
        rows.sort();
        let words: String = rows.iter().map(|(w, c)| format!("{w} {c}\n")).collect();
        let mut pairs: Vec<(&String, &String, &u32)> =
            self.learned_next.iter().flat_map(|(a, next)| next.iter().map(move |(b, c)| (a, b, c))).collect();
        pairs.sort();
        let pairs: String = pairs.iter().map(|(a, b, c)| format!("{a} {b} {c}\n")).collect();
        for (path, text) in [(&self.paths.learned, words), (&self.paths.learned_next, pairs)] {
            crate::config::write_atomic(path, &text).map_err(|err| format!("{}: {err}", path.display()))?;
        }
        Ok(())
    }
}

/// Put `ranked` (best first) into `previous.len()` slots, leaving each
/// previously shown word where it was if it is still in `ranked`. Matching
/// ignores case, so "hello" can become "HELLO" in place as the typed case changes.
fn keep_slots(previous: &[Option<String>], ranked: Vec<String>) -> Vec<Option<String>> {
    let mut ranked: Vec<Option<String>> = ranked.into_iter().map(Some).collect();
    let mut slots: Vec<Option<String>> = previous
        .iter()
        .map(|old| {
            let old = old.as_ref()?;
            let found = ranked.iter().position(|r| r.as_ref().is_some_and(|r| r.to_lowercase() == old.to_lowercase()))?;
            ranked[found].take()
        })
        .collect();
    let mut fresh = ranked.into_iter().flatten();
    for slot in slots.iter_mut().filter(|s| s.is_none()) {
        *slot = fresh.next();
    }
    slots
}

/// Clicks saved by accepting `suggestion` (one click) instead of typing it:
/// Backspace back to the common prefix, the rest of the word, and a space.
fn clicks_saved(typed: &str, suggestion: &str) -> usize {
    let common = typed.chars().zip(suggestion.chars()).take_while(|(a, b)| a == b).count();
    let by_hand = typed.chars().count() - common + suggestion.chars().count() - common + 1;
    by_hand.saturating_sub(1)
}

/// "Hel" + "hello" -> "Hello"; "HEL" + "hello" -> "HELLO"; keeps "I'm" as is.
fn match_case(typed: &str, form: &str) -> String {
    let mut typed_chars = typed.chars().filter(|c| c.is_alphabetic());
    let first_upper = typed_chars.next().is_some_and(char::is_uppercase);
    let rest: Vec<char> = typed_chars.collect();
    if first_upper && !rest.is_empty() && rest.iter().all(|c| c.is_uppercase()) {
        return form.to_uppercase();
    }
    if first_upper {
        let mut chars = form.chars();
        if let Some(first) = chars.next() {
            return first.to_uppercase().chain(chars).collect();
        }
    }
    form.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(paths: Paths) -> Predictor {
        let mut p = Predictor::new(paths);
        p.load_dictionary();
        p
    }

    fn predictor() -> Predictor {
        let data = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/data"));
        load(Paths {
            words: Some(data.join("words.txt")),
            next: Some(data.join("next.txt")),
            learned: PathBuf::from("/nonexistent/learned.txt"),
            learned_next: PathBuf::from("/nonexistent/learned_next.txt"),
        })
    }

    #[test]
    fn forget_clears_memory_and_names_a_file_it_could_not_write() {
        let data = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/data"));
        // Under a file, so not even root can create the folder.
        let mut p = load(Paths {
            words: Some(data.join("words.txt")),
            next: Some(data.join("next.txt")),
            learned: PathBuf::from("/dev/null/learned.txt"),
            learned_next: PathBuf::from("/dev/null/learned_next.txt"),
        });
        p.learn("hello");
        p.learn_pair("hello", "world");
        let err = p.forget().unwrap_err();
        assert!(err.contains("/dev/null/learned.txt"), "{err}");
        assert!(p.learned.is_empty() && p.learned_next.is_empty());
        // Still to be saved, so a later save tries again.
        assert!(p.dirty);

        let dir = std::env::temp_dir().join(format!("pointkeys-forget-{}", std::process::id()));
        let mut p = load(Paths {
            words: Some(data.join("words.txt")),
            next: Some(data.join("next.txt")),
            learned: dir.join("learned.txt"),
            learned_next: dir.join("learned_next.txt"),
        });
        p.learn("hello");
        assert_eq!(p.forget(), Ok(()));
        assert!(!p.dirty);
        assert_eq!(fs::read_to_string(dir.join("learned_next.txt")).unwrap(), "");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unloading_the_dictionary_keeps_what_was_learned() {
        let mut p = predictor();
        p.learn("hello");
        p.learn_pair("hello", "world");
        let before = (p.suggest("hel", None, 5), p.next_words("hello", 5));
        p.unload_dictionary();
        assert!(p.suggest("hel", None, 5).is_empty() && p.next_words("hello", 5).is_empty());
        assert_eq!(p.learned["hello"], 1);
        assert!(p.dirty);
        p.load_dictionary();
        assert_eq!((p.suggest("hel", None, 5), p.next_words("hello", 5)), before);
    }

    #[test]
    fn next_words_come_from_the_shipped_list() {
        let p = predictor();
        assert_eq!(p.next_words("how", 2), ["to", "many"]);
        assert_eq!(p.next_words("How", 1), ["to"]);
        assert_eq!(p.next_words("i", 1), ["don't"]);
        // Dictionary spelling: "im" finds "I'm".
        assert_eq!(p.next_words("im", 1), ["not"]);
        assert!(p.next_words("xqzzyv", 5).is_empty());
    }

    #[test]
    fn shipped_list_has_no_names() {
        let p = predictor();
        for word in ["see", "thank", "want", "tell", "ask", "with", "and"] {
            let next = p.next_words(word, 5);
            assert!(!next.iter().any(|w| ["Tom", "tom", "Mary", "Boston"].contains(&w.as_str())), "{word}: {next:?}");
        }
    }

    /// Slurs taken out of `data/words.txt`, with the `next.txt` lines for the
    /// words after them, so they are never suggested, offered as a next word,
    /// or learned. Typing them still works. Keep them out if the list is
    /// ever rebuilt.
    const SLURS: &str = "nigga niggas nigger niggers chink chinks kike gook gooks spic spics wop dago Jap Japs coon coons darkie darkies honky \
        redskins squaw mulatto negro Negroes Negros wetback kraut krauts gyp fag fags faggot faggots fagot dyke dykes homo homos \
        poofter retard retards retarded spastic mongoloid midget midgets cunt cunts whore whores slut sluts slutty twat twats";

    #[test]
    fn shipped_lists_have_no_slurs() {
        let p = predictor();
        let slurs: Vec<&str> = SLURS.split_whitespace().collect();
        assert_eq!(slurs.len(), 56);
        for slur in &slurs {
            assert!(p.words.find(slur).is_none(), "{slur} is in words.txt");
        }
        let data = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/data"));
        for line in fs::read_to_string(data.join("next.txt")).unwrap().lines() {
            for field in line.split(' ') {
                let word = field.rsplit_once(':').map_or(field, |(word, _)| word);
                assert!(!slurs.iter().any(|slur| slur.eq_ignore_ascii_case(word)), "{word} in next.txt: {line}");
            }
        }
        // Everyday words that start the same way are still suggested.
        for (typed, word) in
            [("nig", "night"), ("chin", "china"), ("cun", "cunning"), ("reta", "retail"), ("mid", "middle"), ("neg", "negative")]
        {
            assert!(p.suggest(typed, None, 5).contains(&word.to_string()), "{typed}: {:?}", p.suggest(typed, None, 5));
        }
    }

    #[test]
    fn days_months_and_languages_are_kept() {
        let p = predictor();
        assert!(p.next_words("speak", 5).contains(&"English".to_string()));
        assert!(p.next_words("on", 5).len() == 5);
        assert!(!p.next_words("Monday", 5).is_empty());
        assert!(!p.next_words("December", 5).is_empty());
    }

    #[test]
    fn learned_pairs_boost_and_add_next_words() {
        let mut p = predictor();
        assert_ne!(p.next_words("how", 1), ["are"]);
        for _ in 0..30 {
            p.learn_pair("How", "are");
        }
        assert_eq!(p.next_words("how", 1), ["are"]);
        // A pair the shipped list doesn't have.
        for _ in 0..3 {
            p.learn_pair("speak", "English");
        }
        assert!(p.next_words("speak", 5).contains(&"English".to_string()));
        p.learn_pair("speak", "xqzzyv"); // not a dictionary word: never stored
        assert!(!p.learned_next["speak"].contains_key("xqzzyv"));
    }

    #[test]
    fn likely_next_words_come_first_while_typing() {
        let p = predictor();
        // On its own, "m" isn't completed to "many" or "much" first.
        let plain = p.suggest("m", None, 5);
        assert_ne!(plain[0], "many");
        // After "how", the common next words starting with "m" lead, best first.
        let after_how = p.suggest("m", Some("how"), 5);
        assert_eq!(after_how[..2], ["many", "much"]);
        // The rest of the strip is still filled by frequency.
        assert_eq!(after_how[2..], plain.iter().filter(|w| *w != "many" && *w != "much").take(3).cloned().collect::<Vec<_>>());
        // Case of the typed prefix and of the previous word doesn't matter.
        assert_eq!(p.suggest("M", Some("How"), 1), ["Many"]);
        // A previous word with no next-word data changes nothing.
        assert_eq!(p.suggest("m", Some("xqzzyv"), 5), plain);
    }

    #[test]
    fn learned_pairs_lead_while_typing() {
        let mut p = predictor();
        // "how are" isn't in the shipped list; one use puts it first.
        assert_ne!(p.suggest("a", Some("how"), 1), ["are"]);
        p.learn_pair("how", "are");
        assert_eq!(p.suggest("a", Some("how"), 1), ["are"]);
    }

    #[test]
    fn ranks_by_frequency() {
        let p = predictor();
        assert_eq!(p.suggest("hel", None, 3)[0], "help");
        assert!(p.suggest("hel", None, 5).contains(&"hello".to_string()));
        assert_eq!(p.suggest("th", None, 1), vec!["the"]);
    }

    #[test]
    fn apostrophes_and_case() {
        let p = predictor();
        assert_eq!(p.suggest("dont", None, 1), vec!["don't"]);
        assert_eq!(p.suggest("Hel", None, 1), vec!["Help"]);
        assert_eq!(p.suggest("HEL", None, 1), vec!["HELP"]);
        assert_eq!(p.suggest("im", None, 1), vec!["I'm"]);
    }

    #[test]
    fn dictionary_only_ignores_what_was_learned_and_keeps_it() {
        let mut p = predictor();
        for _ in 0..3 {
            p.learn("hello");
        }
        for _ in 0..30 {
            p.learn_pair("how", "are");
        }
        p.set_use_learned(false);
        assert_eq!(p.suggest("hel", None, 1), ["help"]);
        assert_ne!(p.next_words("how", 1), ["are"]);
        p.set_use_learned(true);
        assert_eq!(p.suggest("hel", None, 1), ["hello"]);
        assert_eq!(p.next_words("how", 1), ["are"]);
    }

    #[test]
    fn learning_boosts() {
        let mut p = predictor();
        let before = p.suggest("hel", None, 1);
        assert_eq!(before, vec!["help"]);
        for _ in 0..3 {
            p.learn("hello");
        }
        assert_eq!(p.suggest("hel", None, 1), vec!["hello"]);
        p.learn("xqzzyv"); // not a dictionary word: never stored
        assert!(!p.learned.contains_key("xqzzyv"));
    }

    #[test]
    fn suggestions_must_save_a_click() {
        let p = predictor();
        assert!(p.suggest("hel", None, 5).contains(&"help".to_string()));
        assert!(!p.suggest("hello", None, 5).contains(&"hello".to_string()));
        assert_eq!(p.suggest("dont", None, 5), vec!["don't"]);
        assert_eq!(clicks_saved("hel", "help"), 1);
        assert_eq!(clicks_saved("hel", "hello"), 2);
        assert_eq!(clicks_saved("dont", "don't"), 3);
        assert_eq!(clicks_saved("hello", "hello"), 0);
    }

    #[test]
    fn shown_words_keep_their_slots() {
        let s = |w: &str| Some(w.to_string());
        // "helped" and "helping" stay put; "help" left, so its slot takes the best new word.
        let previous = [s("hello"), s("help"), s("helping"), None];
        let ranked = vec!["helped".to_string(), "hello".to_string(), "helping".to_string(), "helix".to_string()];
        assert_eq!(keep_slots(&previous, ranked), [s("hello"), s("helped"), s("helping"), s("helix")]);
        // Case changes in place.
        assert_eq!(keep_slots(&[s("hello"), None], vec!["HELP".into(), "HELLO".into()]), [s("HELLO"), s("HELP")]);
        // Not enough words: slots stay empty.
        assert_eq!(keep_slots(&[None, None], vec!["hello".into()]), [s("hello"), None]);
    }

    #[test]
    fn arranging_from_the_shown_strip_changes_nothing() {
        // What the app relies on to undo a misclick: arranging the same word
        // again from the strip it showed gives that strip back.
        let p = predictor();
        let mut slots = vec![None; 5];
        for typed in ["s", "sh", "sha", "shap"] {
            slots = p.arrange(typed, Some("the"), &slots);
        }
        assert_eq!(p.arrange("shap", Some("the"), &slots), slots);
        // Arranging "shap" from an empty strip can give a different order,
        // which is why the shown strip is kept.
        assert!(slots.iter().flatten().count() > 1);
    }

    #[test]
    fn typing_on_keeps_suggestions_in_place() {
        let p = predictor();
        let empty = vec![None; 5];
        let first = p.arrange("hel", None, &empty);
        let next = p.arrange("help", None, &first);
        // Every word shown for "hel" that is still a suggestion for "help"
        // is in the same slot.
        for (i, word) in first.iter().enumerate() {
            if let Some(word) = word
                && next.contains(&Some(word.clone()))
            {
                assert_eq!(next[i].as_ref(), Some(word), "{word} moved");
            }
        }
        assert!(next.iter().flatten().all(|w| w.starts_with("help")));
    }
}
