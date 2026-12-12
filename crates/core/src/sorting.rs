//! Payees and payments the user sorted into groups by clicking.
//! Kept in `data/sorting.toml`, apart from the hand-written `groups.toml`.

use crate::store::{read_toml, Dirs};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Mutex;

const FILE: &str = "sorting.toml";

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Sorting {
    /// Group by payee name, in lowercase.
    pub payees: BTreeMap<String, String>,
    /// Groups of payments sorted on their own, by payee and `learn::payment_key`.
    pub payments: BTreeMap<String, BTreeMap<String, String>>,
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
    let (payee, group) = (payee.to_lowercase(), checked(group)?);
    change(dirs, |sorting| {
        if group.is_empty() {
            sorting.payees.remove(&payee);
        } else {
            sorting.payees.insert(payee, group.to_string());
        }
    })
}

/// Like `sort_payee`, but only for the payments with these keys.
pub fn sort_payments(dirs: &Dirs, payee: &str, keys: &[&str], group: &str) -> Result<()> {
    let (payee, group) = (payee.to_lowercase(), checked(group)?);
    change(dirs, |sorting| {
        let payments = sorting.payments.entry(payee.clone()).or_default();
        for key in keys {
            if group.is_empty() {
                payments.remove(*key);
            } else {
                payments.insert(key.to_string(), group.to_string());
            }
        }
        if payments.is_empty() {
            sorting.payments.remove(&payee);
        }
    })
}

fn checked(group: &str) -> Result<&str> {
    let group = group.trim();
    if group.chars().count() > 60 {
        bail!("Use up to 60 characters for the group");
    }
    Ok(group)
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
