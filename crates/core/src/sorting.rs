//! Payees the user sorted into groups by clicking, and what follows from that for others.
//! Kept in `data/sorting.toml`, apart from the hand-written `groups.toml`.

use crate::store::{read_toml, Dirs};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Mutex;

const FILE: &str = "sorting.toml";

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Sorting {
    /// Group by payee name, in lowercase.
    pub payees: BTreeMap<String, String>,
    /// Groups that aren't normal spending or income.
    pub types: BTreeMap<String, GroupType>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupType {
    /// Money put aside; what comes back reduces it and is no income.
    Saved,
    /// Left out of the report.
    Ignored,
}

/// The first two words, as shops add branch numbers and towns to their name. Empty if the
/// name has no words, which is never alike.
pub(crate) fn alike_key(payee: &str) -> String {
    words(payee).take(2).collect::<Vec<_>>().join(" ")
}

pub(crate) fn first_word(payee: &str) -> Option<&str> {
    words(payee).next()
}

/// Digits and short parts differ between branches of a shop, so they don't count as words.
fn words(payee: &str) -> impl Iterator<Item = &str> {
    payee
        .split(|c: char| !c.is_alphabetic())
        .filter(|w| w.chars().count() > 2)
}

impl Sorting {
    /// Groups for payees with a name like the sorted ones. Payees that are alike but were
    /// sorted into different groups say nothing about others.
    pub(crate) fn learned(&self) -> HashMap<String, String> {
        let mut groups: HashMap<String, BTreeSet<&String>> = HashMap::new();
        for (payee, group) in &self.payees {
            groups.entry(alike_key(payee)).or_default().insert(group);
        }
        groups
            .into_iter()
            .filter(|(key, groups)| !key.is_empty() && groups.len() == 1)
            .filter_map(|(key, groups)| Some((key, groups.first()?.to_string())))
            .collect()
    }
}

pub fn load(dirs: &Dirs) -> Result<Sorting> {
    let path = dirs.data.join(FILE);
    if path.exists() {
        read_toml(&path)
    } else {
        Ok(Sorting::default())
    }
}

/// Puts the payee into the group, or takes it out again if the group is empty.
pub fn sort_payee(dirs: &Dirs, payee: &str, group: &str) -> Result<()> {
    let (payee, group) = (payee.to_lowercase(), group.trim());
    if group.chars().count() > 60 {
        bail!("Use up to 60 characters for the group");
    }
    change(dirs, |sorting| {
        if group.is_empty() {
            sorting.payees.remove(&payee);
        } else {
            sorting.payees.insert(payee, group.to_string());
        }
    })
}

/// `None` makes it a normal group for spending and income.
pub fn set_type(dirs: &Dirs, group: &str, group_type: Option<GroupType>) -> Result<()> {
    change(dirs, |sorting| {
        match group_type {
            Some(t) => sorting.types.insert(group.to_string(), t),
            None => sorting.types.remove(group),
        };
    })
}

fn change(dirs: &Dirs, edit: impl FnOnce(&mut Sorting)) -> Result<()> {
    // Two quick clicks must not overwrite each other's change.
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let mut sorting = load(dirs)?;
    edit(&mut sorting);
    std::fs::create_dir_all(&dirs.data)?;
    let path = dirs.data.join(FILE);
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, toml::to_string(&sorting)?)
        .with_context(|| format!("Writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}
