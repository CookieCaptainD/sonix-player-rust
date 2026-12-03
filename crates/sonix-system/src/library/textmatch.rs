//! The one matching rule behind every search and every list filter: a query
//! is split into words (folded as foldcase() folds, so case and accents do
//! not count) and tried in three stages, each only when the one before it
//! found nothing:
//!
//!   1. `Ordered`: every word, in the order typed, anywhere in the name:
//!      "Harry Potter" is `%harry%potter%`;
//!   2. `All`: every word anywhere: `%harry%` AND `%potter%`;
//!   3. `Any`: one word is enough: `%harry%` OR `%potter%`.
//!
//! The same rule twice over: as LIKE conditions for SQLite (`sql_condition`
//! with `like_patterns`) and in memory (`matches`, `filter_staged`) for the
//! short lists kept in RAM. An empty query matches everything.

use crate::library::library::collate;

/// The longest query taken, in characters.
pub const QUERY_MAX: usize = 255;
/// At most this many words count; the rest of a long query is ignored.
pub const WORDS_MAX: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Ordered,
    All,
    Any,
}

impl Stage {
    pub const ALL_STAGES: [Stage; 3] = [Stage::Ordered, Stage::All, Stage::Any];
}

/// A query made ready: its folded words.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    words: Vec<String>,
}

impl Query {
    pub fn new(text: &str) -> Query {
        let cut: String = text.chars().take(QUERY_MAX).collect();
        let folded = collate::fold_text(&cut);
        let words = folded.split_whitespace().take(WORDS_MAX).map(str::to_string).collect();
        Query { words }
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    pub fn words(&self) -> &[String] {
        &self.words
    }

    /// The stages worth trying, in order: one word makes all three the same,
    /// so it is tried once, as `All`.
    pub fn stages(&self) -> &'static [Stage] {
        match self.words.len() {
            0 => &[],
            1 => &Stage::ALL_STAGES[1..2],
            _ => &Stage::ALL_STAGES,
        }
    }

    /// The LIKE patterns of a stage, LIKE's own characters escaped with `\`:
    /// one for `Ordered`, one per word for the others.
    pub fn like_patterns(&self, stage: Stage) -> Vec<String> {
        match stage {
            Stage::Ordered => {
                let mut p = String::from("%");
                for w in &self.words {
                    escape_into(w, &mut p);
                    p.push('%');
                }
                vec![p]
            }
            Stage::All | Stage::Any => self
                .words
                .iter()
                .map(|w| {
                    let mut p = String::from("%");
                    escape_into(w, &mut p);
                    p.push('%');
                    p
                })
                .collect(),
        }
    }

    /// Whether a name, folded with `fold`, matches at a stage.
    pub fn matches_folded(&self, stage: Stage, folded: &str) -> bool {
        if self.words.is_empty() {
            return true;
        }
        match stage {
            Stage::Ordered => {
                let mut rest = folded;
                for w in &self.words {
                    match rest.find(w.as_str()) {
                        Some(at) => rest = &rest[at + w.len()..],
                        None => return false,
                    }
                }
                true
            }
            Stage::All => self.words.iter().all(|w| folded.contains(w.as_str())),
            Stage::Any => self.words.iter().any(|w| folded.contains(w.as_str())),
        }
    }

    pub fn matches(&self, stage: Stage, name: &str) -> bool {
        self.matches_folded(stage, &fold(name))
    }
}

/// Case and accents folded away, as foldcase() in SQL does.
pub fn fold(text: &str) -> String {
    collate::fold_text(text)
}

/// The function SQLite calls foldcase(): registered on every database a
/// condition from `sql_condition` runs against.
pub fn sql_foldcase(a: &[Option<&[u8]>]) -> String {
    fold(&String::from_utf8_lossy(a.first().copied().flatten().unwrap_or(b"")))
}

fn escape_into(word: &str, out: &mut String) {
    for c in word.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
}

/// The WHERE condition of a stage over `expr`, its patterns bound from
/// parameter `first` on (`?first`, `?first+1`, ...), as many as
/// `like_patterns` gives for the same stage and query.
pub fn sql_condition(stage: Stage, patterns: usize, expr: &str, first: usize) -> String {
    let one = |k: usize| format!("foldcase({expr}) LIKE ?{} ESCAPE '\\'", first + k);
    let join = match stage {
        Stage::Ordered | Stage::All => " AND ",
        Stage::Any => " OR ",
    };
    let parts: Vec<String> = (0..patterns.max(1)).map(one).collect();
    format!("({})", parts.join(join))
}

/// The positions of the names that match, at the first stage that matches
/// any; every position (and no stage) for an empty query.
pub fn filter_staged<T>(items: &[T], query: &Query, name: impl Fn(&T) -> &str) -> (Vec<usize>, Option<Stage>) {
    if query.is_empty() {
        return ((0..items.len()).collect(), None);
    }
    let folded: Vec<String> = items.iter().map(|i| fold(name(i))).collect();
    let mut last = None;
    for &stage in query.stages() {
        last = Some(stage);
        let hits: Vec<usize> = folded.iter().enumerate().filter(|(_, f)| query.matches_folded(stage, f)).map(|(k, _)| k).collect();
        if !hits.is_empty() {
            return (hits, Some(stage));
        }
    }
    (Vec::new(), last)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: [&str; 5] = ["Harry Potter und der Stein der Weisen", "Potter, Harry", "Dirty Harry", "Der kleine Hobbit", "Ärger im Paradies"];

    fn hits(q: &str) -> (Vec<&'static str>, Option<Stage>) {
        let (ix, st) = filter_staged(&NAMES, &Query::new(q), |s| s);
        (ix.into_iter().map(|i| NAMES[i]).collect(), st)
    }

    #[test]
    fn empty_query_keeps_everything() {
        assert_eq!(hits(""), (NAMES.to_vec(), None));
        assert_eq!(hits("   "), (NAMES.to_vec(), None));
        assert!(Query::new(" ").stages().is_empty());
    }

    #[test]
    fn first_stage_wins() {
        // Harry, potter after it: only the first.
        assert_eq!(hits("Harry Potter"), (vec![NAMES[0]], Some(Stage::Ordered)));
        assert_eq!(hits("harry stein weisen"), (vec![NAMES[0]], Some(Stage::Ordered)));
        // Not at the start either: "der ... weisen" sits inside the first.
        assert_eq!(hits("der weisen"), (vec![NAMES[0]], Some(Stage::Ordered)));
        assert_eq!(hits("rry pot"), (vec![NAMES[0]], Some(Stage::Ordered)));
    }

    #[test]
    fn falls_back_to_all_words() {
        // Nothing begins with "potter harry" in that order but two hold both.
        assert_eq!(hits("Weisen Harry"), (vec![NAMES[0]], Some(Stage::All)));
        assert_eq!(hits("potter harry"), (vec![NAMES[1]], Some(Stage::Ordered)));
        assert_eq!(hits("stein potter"), (vec![NAMES[0]], Some(Stage::All)));
        // A single word inside a name: stage two.
        assert_eq!(hits("hobbit"), (vec![NAMES[3]], Some(Stage::All)));
    }

    #[test]
    fn falls_back_to_any_word() {
        assert_eq!(hits("dirty hobbit"), (vec![NAMES[2], NAMES[3]], Some(Stage::Any)));
        assert_eq!(hits("zzz yyy"), (vec![], Some(Stage::Any)));
        assert_eq!(hits("zzz"), (vec![], Some(Stage::All)));
    }

    #[test]
    fn case_and_accents_do_not_count() {
        assert_eq!(hits("HARRY POTTER").0, vec![NAMES[0]]);
        assert_eq!(hits("ärger").0, vec![NAMES[4]]);
        assert_eq!(hits("ARGER").0, vec![NAMES[4]]);
        assert!(Query::new("Ärger").matches(Stage::Ordered, "ärger im paradies"));
    }

    #[test]
    fn like_patterns_escape() {
        let q = Query::new("100% a_b");
        assert_eq!(q.like_patterns(Stage::Ordered), vec!["%100\\%%a\\_b%".to_string()]);
        assert_eq!(q.like_patterns(Stage::All), vec!["%100\\%%".to_string(), "%a\\_b%".to_string()]);
        assert_eq!(sql_condition(Stage::Any, 2, "name", 2), "(foldcase(name) LIKE ?2 ESCAPE '\\' OR foldcase(name) LIKE ?3 ESCAPE '\\')");
        assert_eq!(sql_condition(Stage::Ordered, 1, "n", 1), "(foldcase(n) LIKE ?1 ESCAPE '\\')");
    }

    #[test]
    fn ordered_needs_the_words_in_turn() {
        let q = Query::new("a b");
        assert!(q.matches(Stage::Ordered, "a x b"));
        assert!(!q.matches(Stage::Ordered, "b a"));
        assert!(q.matches(Stage::Ordered, "xa b"));
        assert_eq!(Query::new("one").stages(), &[Stage::All]);
        // The same word twice needs two places.
        let q = Query::new("ab ab");
        assert!(!q.matches(Stage::Ordered, "ab"));
        assert!(q.matches(Stage::Ordered, "abab"));
    }
}
