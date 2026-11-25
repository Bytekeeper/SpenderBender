//! Sums spending per group and month. Groups come from a TOML file that maps bank line
//! parties and receipt item names to group names.

use crate::import::{import, ImportConfig, Record};
use ahash::AHashMap;
use anyhow::{anyhow, bail, Context, Result};
use chrono::{Datelike, NaiveDate};
use regex::Regex;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fmt::{Display, Error, Formatter};
use std::path::Path;

#[derive(PartialEq, Eq, Hash, Copy, Clone, Serialize)]
pub struct MonthYear {
    pub month: u32,
    pub year: i32,
}

impl Display for MonthYear {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), Error> {
        write!(f, "{} {}", self.year, self.month)
    }
}

impl PartialOrd for MonthYear {
    fn partial_cmp(&self, rhs: &Self) -> Option<Ordering> {
        Some(self.cmp(rhs))
    }
}

impl Ord for MonthYear {
    fn cmp(&self, rhs: &Self) -> Ordering {
        self.year
            .cmp(&rhs.year)
            .then_with(|| (self.month as u8).cmp(&(rhs.month as u8)))
    }
}

impl From<NaiveDate> for MonthYear {
    fn from(date: NaiveDate) -> Self {
        Self {
            month: date.month(),
            year: date.year(),
        }
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct GroupConfig {
    /// Groups for bank lines, by party. A table keeps the file order, so the first matching
    /// line wins.
    #[serde(default)]
    parties: toml::Table,
    /// Groups for receipt items, by item name, also first match wins. Items without a match
    /// count in their shop's group.
    #[serde(default)]
    items: toml::Table,
}

#[derive(Serialize)]
pub struct Aggregate {
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub stats_summary: Vec<(String, f64)>,
    pub stats_monthly: Vec<(MonthYear, Vec<(String, f64)>)>,
    pub stats_grouped: Vec<(String, Vec<(MonthYear, f64)>)>,
    /// Parties of bank lines that no `[parties]` entry matches; they are their own group.
    pub parties_without_group: BTreeSet<String>,
    /// Receipt items that no `[items]` entry matches; they count in their shop's group.
    pub items_without_group: BTreeSet<String>,
}

impl Aggregate {
    /// Both the first and the last day count.
    pub fn days(&self) -> i64 {
        (self.end - self.start).num_days() + 1
    }

    /// Scales an amount over the whole period to an average month.
    pub fn per_month(&self, amount: f64) -> f64 {
        amount * (30.0 / self.days() as f64)
    }
}

fn matchers(table: &toml::Table) -> Result<Vec<(Regex, String)>> {
    let mut matchers = Vec::new();
    for (regex, group) in table {
        let group = group
            .as_str()
            .ok_or_else(|| anyhow!("'{regex}': the group must be a string"))?;
        let regex = Regex::new(regex).with_context(|| format!("'{regex}'"))?;
        matchers.push((regex, group.to_string()));
    }
    Ok(matchers)
}

struct Groups {
    group_matchers: Vec<(Regex, String)>,
    item_matchers: Vec<(Regex, String)>,
    parties_without_group: BTreeSet<String>,
    items_without_group: BTreeSet<String>,
    stats_summary: AHashMap<String, f64>,
    stats_monthly: AHashMap<MonthYear, AHashMap<String, f64>>,
    start: NaiveDate,
    end: NaiveDate,
}

impl Groups {
    fn new(config: GroupConfig) -> Result<Self> {
        Ok(Self {
            group_matchers: matchers(&config.parties)?,
            item_matchers: matchers(&config.items)?,
            parties_without_group: Default::default(),
            items_without_group: Default::default(),
            stats_summary: AHashMap::new(),
            stats_monthly: AHashMap::new(),
            start: NaiveDate::MAX,
            end: NaiveDate::MIN,
        })
    }

    /// `item` is the name of a receipt item that replaces part of a bank line.
    fn push(&mut self, record: Record<'_>, item: Option<&str>) {
        let party = if record.amount < 0.0 {
            record.party2.to_string().to_lowercase()
        } else {
            record.party1.to_string().to_lowercase()
        };
        let party_group = self
            .group_matchers
            .iter()
            .find(|(regex, _)| regex.is_match(&party))
            .map(|(_, group)| group.clone());
        let item_group = item.and_then(|name| {
            let name = name.to_lowercase();
            self.item_matchers
                .iter()
                .find(|(regex, _)| regex.is_match(&name))
                .map(|(_, group)| group.clone())
        });
        if let (Some(name), None) = (item, &item_group) {
            self.items_without_group.insert(name.to_string());
        }
        if item_group.is_none() && party_group.is_none() {
            self.parties_without_group.insert(party.clone());
        }
        let key = &item_group.or(party_group).unwrap_or(party);
        *self.stats_summary.entry(key.clone()).or_insert(0.0) += record.amount;
        *self
            .stats_monthly
            .entry(record.date.into())
            .or_default()
            .entry(key.clone())
            .or_insert(0.0) += record.amount;
        self.start = self.start.min(record.date);
        self.end = self.end.max(record.date);
    }

    fn aggregate(self) -> Result<Aggregate> {
        let mut stats_summary: Vec<_> = self.stats_summary.into_iter().collect();
        stats_summary.sort_by_key(|(_, amount)| ordered_float::OrderedFloat(*amount));

        let mut stats_monthly: Vec<_> = self
            .stats_monthly
            .iter()
            .map(|(m_y, e)| {
                let mut entries: Vec<_> = e.clone().into_iter().collect();
                entries.sort_by_key(|(_, amount)| ordered_float::OrderedFloat(-amount.abs()));
                entries.truncate(20);

                (*m_y, entries)
            })
            .collect();
        stats_monthly.sort_by_key(|(m_y, _)| *m_y);
        let stats_grouped: Vec<_> = stats_summary
            .iter()
            .map(|(g, _)| {
                // In the order of stats_monthly, so the values line up with its months.
                let values: Vec<_> = stats_monthly
                    .iter()
                    .map(|(m_y, _)| (*m_y, self.stats_monthly[m_y].get(g).copied().unwrap_or(0.0)))
                    .collect();
                (g.clone(), values)
            })
            .collect();

        Ok(Aggregate {
            start: self.start,
            end: self.end,
            stats_summary,
            stats_monthly,
            stats_grouped,
            parties_without_group: self.parties_without_group,
            items_without_group: self.items_without_group,
        })
    }
}

/// Which spending to sum; `None` and an empty list mean no limit.
#[derive(Default)]
pub struct Filter {
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    /// Cash receipts are in the account "cash".
    pub accounts: Vec<String>,
}

pub fn load_groups(path: &Path) -> Result<GroupConfig> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("Reading {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("Parsing {}", path.display()))
}

/// Sums the spending in the database, with receipt items in place of the bank lines they
/// explain.
pub fn spending(conn: &Connection, groups: GroupConfig, filter: &Filter) -> Result<Aggregate> {
    let mut groups = Groups::new(groups)?;
    let mut stmt = conn
        .prepare("select date, account, party1, party2, name, cents, receipt_id from spending")?;
    let mut rows = stmt.query([])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        let date: NaiveDate = row.get::<_, String>(0)?.parse()?;
        let account: String = row.get(1)?;
        if filter.from.is_some_and(|from| date < from)
            || filter.to.is_some_and(|to| date > to)
            || !(filter.accounts.is_empty() || filter.accounts.contains(&account))
        {
            continue;
        }
        let (party1, party2, name): (String, String, String) =
            (row.get(2)?, row.get(3)?, row.get(4)?);
        let cents: i64 = row.get(5)?;
        let receipt_id: Option<i64> = row.get(6)?;
        let record = Record {
            date,
            party1: &party1,
            party2: &party2,
            description: &name,
            amount: cents as f64 / 100.0,
        };
        groups.push(record, receipt_id.map(|_| name.as_str()));
        count += 1;
    }
    if count == 0 {
        bail!("No spending in the database for these options; run `spenben rebuild` first?");
    }
    groups.aggregate()
}

/// Sums one bank export directly, without the database.
pub fn statement_file(
    file: &Path,
    format: &ImportConfig,
    groups: GroupConfig,
) -> Result<Aggregate> {
    let mut groups = Groups::new(groups)?;
    import(file, format, |record| groups.push(record, None))?;
    groups.aggregate()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The chart pairs these values with the months of stats_monthly by position.
    #[test]
    fn group_values_follow_month_order() {
        let mut groups = Groups::new(GroupConfig::default()).unwrap();
        for month in [5, 2, 7, 1, 4, 6, 3] {
            groups.push(
                Record {
                    date: NaiveDate::from_ymd_opt(2026, month, 1).unwrap(),
                    party1: "Me",
                    party2: "Bakery",
                    description: "",
                    amount: -(month as f64),
                },
                None,
            );
        }
        let result = groups.aggregate().unwrap();
        let months: Vec<u32> = result.stats_monthly.iter().map(|(m, _)| m.month).collect();
        assert_eq!(months, [1, 2, 3, 4, 5, 6, 7]);
        let (_, values) = &result.stats_grouped[0];
        let amounts: Vec<f64> = values.iter().map(|(_, a)| *a).collect();
        assert_eq!(amounts, [-1.0, -2.0, -3.0, -4.0, -5.0, -6.0, -7.0]);
    }
}
