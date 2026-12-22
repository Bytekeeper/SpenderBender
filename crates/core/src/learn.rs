//! Guesses the group of a payment from the words it shares with payments already sorted.

use crate::store::{list_files, read_toml, Dirs};
use anyhow::Result;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Evidence from which a group is assigned, if no other group has more than `DOUBT`.
const CERTAIN: f64 = 0.75;
const DOUBT: f64 = 0.25;
/// Evidence from which a group is suggested.
const WORTH_ASKING: f64 = 0.4;

/// The files in `formats/words/`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct WordFile {
    common: Vec<String>,
    short: BTreeMap<String, String>,
    sections: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Default)]
pub(crate) struct Words {
    common: HashSet<String>,
    short: HashMap<String, String>,
    /// The words of an entry, and its section.
    entries: HashMap<Vec<String>, String>,
    longest_entry: usize,
}

impl Words {
    pub(crate) fn load(dirs: &Dirs) -> Result<Words> {
        let mut words = Words::default();
        for path in list_files(&dirs.formats.join("words"), &["toml"])? {
            words.add(read_toml(&path)?);
        }
        Ok(words)
    }

    fn add(&mut self, file: WordFile) {
        self.common
            .extend(file.common.iter().flat_map(|w| split(w)));
        for (short, long) in &file.short {
            self.short.insert(fold(short), fold(long));
        }
        for (section, entries) in file.sections {
            for entry in entries {
                let entry = split(&entry);
                self.longest_entry = self.longest_entry.max(entry.len());
                self.entries.insert(entry, section.clone());
            }
        }
    }

    fn tokens(&self, text: &str) -> Vec<String> {
        split(text)
            .into_iter()
            .map(|t| self.short.get(&t).cloned().unwrap_or(t))
            .collect()
    }

    /// Sections with an entry in the text, and that entry. An entry inside a longer one
    /// doesn't count: "globus baumarkt" is no food.
    fn sections(&self, tokens: &[String]) -> BTreeMap<&str, String> {
        let mut found = BTreeMap::new();
        let mut start = 0;
        while start < tokens.len() {
            let longest = self.longest_entry.min(tokens.len() - start);
            let hit = (1..=longest)
                .rev()
                .find_map(|n| Some((n, self.entries.get(&tokens[start..start + n])?)));
            if let Some((n, section)) = hit {
                found.insert(section.as_str(), tokens[start..start + n].join(" "));
                start += n;
            } else {
                start += 1;
            }
        }
        found
    }

    /// The words to learn from.
    fn telling(&self, tokens: &[String]) -> BTreeSet<String> {
        tokens
            .iter()
            .filter(|t| t.len() > 2 && !self.common.contains(*t))
            .cloned()
            .collect()
    }
}

/// Banks and shops write "Bäcker", "Baecker" or "Backer" for the same name.
pub(crate) fn fold(text: &str) -> String {
    text.to_lowercase()
        .replace('ß', "ss")
        .replace("ae", "a")
        .replace("oe", "o")
        .replace("ue", "u")
        .chars()
        .map(|c| match c {
            'ä' | 'à' | 'á' | 'â' => 'a',
            'ö' | 'ó' | 'ô' => 'o',
            'ü' | 'ú' => 'u',
            'é' | 'è' | 'ê' => 'e',
            c => c,
        })
        .collect()
}

/// Words without dates, card numbers and references, which differ with every payment.
fn split(text: &str) -> Vec<String> {
    let text = fold(text).replace(['&', '+'], " & ");
    let parts: Vec<&str> = text
        .split(|c: char| !c.is_alphanumeric() && c != '&')
        .filter(|w| !w.is_empty())
        .collect();
    let mut words = Vec::new();
    let mut rest = parts.as_slice();
    while let Some((word, after)) = rest.split_first() {
        // "H&M" stays one word, as loose letters are also in legal forms like "S.C.A.".
        if let [a, "&", b, ..] = rest {
            if a.chars().count() == 1 && b.chars().count() == 1 {
                words.push(format!("{a}&{b}"));
                rest = &rest[3..];
                continue;
            }
        }
        let digits = word.chars().any(|c| c.is_ascii_digit());
        let letters = word.chars().any(char::is_alphabetic);
        if letters && (!digits || word.len() <= 4) {
            words.push(word.to_string());
        }
        rest = after;
    }
    words
}

/// Same for payments that differ only in dates and numbers.
pub(crate) fn payment_key(description: &str) -> String {
    let words = split(description);
    if words.is_empty() {
        description
            .to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        words.join(" ")
    }
}

/// The first two longer words, as shops add branch numbers and towns to their name.
pub(crate) fn alike_key(payee: &str) -> String {
    let words = split(payee);
    let long = words.iter().filter(|w| w.len() > 2).take(2);
    long.cloned().collect::<Vec<_>>().join(" ")
}

/// Payments to learn from: all of one payee, or one the user sorted on its own.
pub(crate) struct Example<'a> {
    pub payee: &'a str,
    pub descriptions: Vec<&'a str>,
    pub group: Option<&'a str>,
    /// Sorted on its own, so the payee's name says nothing about the group.
    pub single: bool,
}

#[derive(Default)]
struct Seen {
    /// How many sorted payees have the word, by group.
    groups: BTreeMap<String, f64>,
    unsorted: f64,
}

impl Seen {
    fn sorted(&self) -> f64 {
        self.groups.values().sum()
    }
}

#[derive(Default)]
pub(crate) struct Learner {
    words: Words,
    alike: HashMap<String, BTreeSet<String>>,
    seen: HashMap<String, Seen>,
    sections: HashMap<String, BTreeMap<String, f64>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Guess {
    pub group: String,
    /// Clear enough to assign the group without asking.
    pub certain: bool,
    /// The words that led to it.
    pub because: String,
}

impl Learner {
    pub(crate) fn new(words: Words, examples: &[Example], groups: &BTreeSet<String>) -> Learner {
        let mut learner = Learner::default();
        for example in examples {
            let name = words.tokens(example.payee);
            let descriptions: Vec<_> = example
                .descriptions
                .iter()
                .map(|d| words.tokens(d))
                .collect();
            let Some(group) = example.group else {
                // Counted per payment, so the words around every shop name that PayPal
                // writes are known to be common before they are sorted.
                for tokens in descriptions.iter().chain([&name]) {
                    for word in words.telling(tokens) {
                        learner.seen.entry(word).or_default().unsorted += 1.0;
                    }
                }
                continue;
            };
            let name_words = words.telling(&name);
            let mut telling: BTreeSet<_> =
                descriptions.iter().flat_map(|d| words.telling(d)).collect();
            let mut sections = words.sections(&name);
            if example.single {
                telling.retain(|w| !name_words.contains(w));
                sections.clear();
            } else {
                telling.extend(name_words);
                let key = alike_key(example.payee);
                learner
                    .alike
                    .entry(key)
                    .or_default()
                    .insert(group.to_string());
            }
            if sections.is_empty() {
                sections = descriptions
                    .iter()
                    .flat_map(|d| words.sections(d))
                    .collect();
            }
            for word in telling {
                let seen = learner.seen.entry(word).or_default();
                *seen.groups.entry(group.to_string()).or_default() += 1.0;
            }
            for section in sections.into_keys() {
                let votes = learner.sections.entry(section.to_string()).or_default();
                *votes.entry(group.to_string()).or_default() += 1.0;
            }
        }
        // A group with the name of a section is meant for it, unless the user sorts its payees
        // elsewhere. That is clearer than one sorted payee, so it counts like two.
        for section in words.entries.values() {
            if let Some(group) = groups.iter().find(|g| fold(g) == fold(section)) {
                let votes = learner.sections.entry(section.clone()).or_default();
                if votes.keys().all(|g| g == group) {
                    *votes.entry(group.clone()).or_default() += 2.0;
                }
            }
        }
        learner.words = words;
        learner
    }

    /// Whether the user sorted payees with this name, apart from branch numbers and towns.
    pub(crate) fn knows(&self, alike_key: &str) -> bool {
        self.alike.contains_key(alike_key)
    }

    pub(crate) fn guess(&self, payee: &str, description: &str) -> Option<Guess> {
        let key = alike_key(payee);
        if let Some(groups) = self
            .alike
            .get(&key)
            .filter(|g| g.len() == 1 && !key.is_empty())
        {
            return Some(Guess {
                group: groups.first()?.clone(),
                certain: true,
                because: key,
            });
        }
        let name = self.words.tokens(payee);
        let description = self.words.tokens(description);
        let mut telling = self.words.telling(&name);
        let name_words = telling.clone();
        telling.extend(self.words.telling(&description));
        let mut sections = self.words.sections(&name);
        if sections.is_empty() {
            sections = self.words.sections(&description);
        }

        // Group, evidence and the word it comes from.
        let mut clues: Vec<(&str, f64, String)> = Vec::new();
        for (section, entry) in &sections {
            if let Some((group, evidence)) = self.section_evidence(section) {
                // The same word must not count twice.
                telling.retain(|word| !entry.split(' ').any(|w| w == word));
                clues.push((group, evidence, entry.clone()));
            }
        }
        for word in &telling {
            if let Some((group, evidence)) = self.seen.get(word).and_then(word_evidence) {
                clues.push((group, evidence, word.clone()));
            }
        }
        let assigned = strongest(&clues);
        // Similar letters alone can be chance, as in Bauhaus and Brauhaus.
        if sections.is_empty() {
            for word in name_words
                .iter()
                .filter(|w| self.seen.get(*w).is_none_or(|s| s.groups.is_empty()))
            {
                clues.extend(self.similar(word));
            }
        }
        let (group, evidence, second, because) = strongest(&clues).unwrap_or_default();
        if evidence >= WORTH_ASKING && second < evidence * 0.7 {
            let certain =
                assigned.is_some_and(|(g, e, _, _)| g == group && e >= CERTAIN) && second <= DOUBT;
            return Some(Guess {
                group: group.to_string(),
                certain,
                because,
            });
        }
        // Nothing learned yet, but the word list knows the shop.
        let (section, entry) = sections.first_key_value()?;
        (clues.is_empty() && sections.len() == 1).then(|| Guess {
            group: section.to_string(),
            certain: false,
            because: entry.clone(),
        })
    }

    /// One sorted payee isn't enough to be certain: the user's groups can be finer than the
    /// sections, such as one for each insurance.
    fn section_evidence(&self, section: &str) -> Option<(&str, f64)> {
        let votes = self.sections.get(section)?;
        let (group, most) = votes.iter().max_by(|a, b| a.1.total_cmp(b.1))?;
        Some((group, most / (votes.values().sum::<f64>() + 0.5)))
    }

    /// Weak evidence from joined or cut-off words, like "stadtapotheke" or "apothek".
    fn similar(&self, word: &str) -> Option<(&str, f64, String)> {
        let learned = self.seen.iter().filter_map(|(known, seen)| {
            let (group, evidence) = word_evidence(seen)?;
            Some((known, group, evidence))
        });
        let listed = self.words.entries.iter().filter_map(|(entry, section)| {
            let [known] = entry.as_slice() else {
                return None;
            };
            let (group, evidence) = self.section_evidence(section)?;
            Some((known, group, evidence))
        });
        learned
            .chain(listed)
            .map(|(known, group, evidence)| (group, evidence * 0.6 * alikeness(word, known), known))
            .filter(|(_, evidence, _)| *evidence > 0.0)
            .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.2.cmp(a.2)))
            .map(|(group, evidence, known)| (group, evidence, known.clone()))
    }
}

/// How clearly a word points to one group: more with every sorted payee that has it, less with
/// every unsorted one, as with the name of the user's town.
fn word_evidence(seen: &Seen) -> Option<(&str, f64)> {
    let (group, most) = seen.groups.iter().max_by(|a, b| a.1.total_cmp(b.1))?;
    // The payment to guess is itself one of the unsorted.
    let others = (seen.unsorted - 1.0).max(0.0);
    Some((group, most / (seen.sorted() + 1.0 + 0.5 * others)))
}

/// The best group with its evidence, the evidence for the second best, and the main word.
/// Each clue closes part of the gap to 1.
fn strongest<'a>(clues: &[(&'a str, f64, String)]) -> Option<(&'a str, f64, f64, String)> {
    let mut gaps: BTreeMap<&str, f64> = BTreeMap::new();
    for (group, evidence, _) in clues {
        *gaps.entry(group).or_insert(1.0) *= 1.0 - evidence;
    }
    let mut groups: Vec<_> = gaps.into_iter().map(|(g, gap)| (g, 1.0 - gap)).collect();
    groups.sort_by(|a, b| b.1.total_cmp(&a.1));
    let (group, evidence) = *groups.first()?;
    let second = groups.get(1).map_or(0.0, |(_, e)| *e);
    let of_group = clues.iter().filter(|(g, _, _)| *g == group);
    let (_, _, because) = of_group.max_by(|a, b| a.1.total_cmp(&b.1))?;
    Some((group, evidence, second, because.clone()))
}

/// Share of the shorter word's three-letter pieces that the other word has; 0 below 80 %.
fn alikeness(a: &str, b: &str) -> f64 {
    let pieces = |word: &str| -> HashSet<[char; 3]> {
        let chars: Vec<char> = word.chars().collect();
        chars.windows(3).map(|w| [w[0], w[1], w[2]]).collect()
    };
    let (a, b) = (pieces(a), pieces(b));
    let fewer = a.len().min(b.len());
    // Short words are part of many others by chance.
    if fewer < 4 {
        return 0.0;
    }
    let share = a.intersection(&b).count() as f64 / fewer as f64;
    if share >= 0.8 {
        share
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guess for a payee, from sorted payees and unsorted ones.
    fn guess(
        sorted: &[(&str, &str, &str)],
        unsorted: &[&str],
        payee: &str,
        text: &str,
    ) -> Option<(String, bool)> {
        let file = toml::from_str(
            "common = [\"gmbh\"]\nshort = { apo = \"apotheke\" }\n\
             [sections]\nPharmacy = [\"apotheke\"]\nFood = [\"rewe\", \"edeka\", \"globus\", \"c&a\"]\n\
             DIY = [\"globus baumarkt\"]\n",
        );
        let mut words = Words::default();
        words.add(file.unwrap());
        let example = |payee, text, group| Example {
            payee,
            descriptions: vec![text],
            group,
            single: false,
        };
        let mut examples: Vec<_> = sorted
            .iter()
            .map(|(p, t, g)| example(p, t, Some(*g)))
            .collect();
        examples.extend(
            unsorted
                .iter()
                .chain([&payee])
                .map(|p| example(p, "", None)),
        );
        let learner = Learner::new(words, &examples, &BTreeSet::from(["Food".to_string()]));
        learner.guess(payee, text).map(|g| (g.group, g.certain))
    }

    fn is(group: &str, certain: bool) -> Option<(String, bool)> {
        Some((group.to_string(), certain))
    }

    #[test]
    fn follows_similar_names_and_words() {
        let bakery = ("Bäcker Huber 0012", "", "Bakery");
        assert_eq!(
            guess(&[bakery], &[], "BAECKER HUBER//MUSTERSTADT", ""),
            is("Bakery", true)
        );
        assert_eq!(
            guess(&[bakery], &[], "Huber Bäcker GmbH", ""),
            is("Bakery", true)
        );
        assert_eq!(
            guess(&[bakery], &[], "Bäcker Maier", ""),
            is("Bakery", false)
        );
        assert_eq!(guess(&[bakery], &[], "4711 GmbH", ""), None);
        // Sorted differently, the same name says nothing anymore.
        let cafe = ("Bäcker Huber Cafe", "", "Cafe");
        assert!(guess(&[bakery, cafe], &[], "Bäcker Huber 3", "").is_none_or(|g| !g.1));
    }

    #[test]
    fn a_word_of_many_payees_says_little() {
        let sorted = [
            ("Schreiner Musterstadt", "", "House"),
            ("Dachdecker Musterstadt", "", "House"),
        ];
        assert!(guess(&sorted, &[], "Metall Musterstadt", "").is_some());
        let others = [
            "Zoo Musterstadt",
            "Kino Musterstadt",
            "Amt Musterstadt",
            "Bad Musterstadt",
            "Bus Musterstadt",
            "Eis Musterstadt",
        ];
        assert_eq!(guess(&sorted, &others, "Metall Musterstadt", ""), None);
    }

    #[test]
    fn uses_the_word_list_under_the_users_group_names() {
        // "Food" is a group of the user, "Pharmacy" isn't.
        assert_eq!(guess(&[], &[], "EDEKA Muster", ""), is("Food", true));
        assert_eq!(
            guess(&[], &[], "PayPal", "Einkauf bei REWE"),
            is("Food", true)
        );
        assert_eq!(guess(&[], &[], "Globus Baumarkt", ""), is("DIY", false));
        assert_eq!(guess(&[], &[], "Löwen-Apo", ""), is("Pharmacy", false));
        assert_eq!(guess(&[], &[], "Apollo", ""), None);
        // Initials only count with their "&", not as part of a legal form.
        assert_eq!(guess(&[], &[], "C & A Mode", ""), is("Food", true));
        assert_eq!(guess(&[], &[], "Muster S.C.A.", ""), None);
        let one = ("Löwen Apotheke", "", "Health");
        let two = ("Adler Apotheke", "", "Health");
        assert_eq!(guess(&[one], &[], "Rathaus-Apo", ""), is("Health", false));
        assert_eq!(
            guess(&[one, two], &[], "Rathaus-Apo", ""),
            is("Health", true)
        );
        // Joined and cut-off words are never certain.
        assert_eq!(
            guess(&[one, two], &[], "Stadtapotheke", ""),
            is("Health", false)
        );
        assert_eq!(
            guess(&[one, two], &[], "Hof Apothek", ""),
            is("Health", false)
        );
    }

    #[test]
    fn payments_that_differ_in_numbers_have_one_key() {
        let key = payment_key("1034567/PP.4711, Ihr Einkauf bei Müller am 01.02.2026");
        assert_eq!(
            key,
            payment_key("1099999/PP.4712, Ihr Einkauf bei MUELLER am 05.03.2026")
        );
        assert_ne!(
            key,
            payment_key("1034567/PP.4711, Ihr Einkauf bei Maier am 01.02.2026")
        );
        assert_ne!(payment_key("4711"), payment_key("4712"));
    }
}
