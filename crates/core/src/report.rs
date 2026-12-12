//! Sums spending per group and month. Groups come from a TOML file that maps bank line
//! parties and receipt item names to group names.

use crate::import::{import, ImportConfig, Record};
use crate::sorting::{self, alike_key, first_word, GroupType, Sorting};
use crate::{store, Dirs};
use ahash::AHashMap;
use anyhow::{anyhow, Context, Result};
use chrono::{Datelike, NaiveDate};
use regex::Regex;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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
#[serde(deny_unknown_fields)]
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
    /// Groups of money put aside, neither spending nor income.
    pub saved_groups: BTreeSet<String>,
    /// Groups left out of all sums.
    pub ignored_groups: BTreeSet<String>,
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

/// Who was paid, or who paid.
fn party<'r>(record: &Record<'r>) -> &'r str {
    if record.amount < 0.0 {
        record.party2
    } else {
        record.party1
    }
}

/// Why a payee is in its group, strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortedBy {
    User,
    /// A line in `groups.toml`.
    Rule,
    /// The user sorted payees with a similar name.
    Alike,
}

struct Groups {
    sorting: Sorting,
    /// Groups by `alike_key`.
    learned: HashMap<String, String>,
    ignored_groups: BTreeSet<String>,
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
    fn new(config: GroupConfig, sorting: Sorting) -> Result<Self> {
        Ok(Self {
            learned: sorting.learned(),
            sorting,
            ignored_groups: Default::default(),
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
        // Ignored lines still belong to the period, which the monthly average depends on.
        self.start = self.start.min(record.date);
        self.end = self.end.max(record.date);
        let key = self.group(&record, item);
        let month = self.stats_monthly.entry(record.date.into()).or_default();
        if self.sorting.types.get(&key) == Some(&GroupType::Ignored) {
            self.ignored_groups.insert(key);
            return;
        }
        *month.entry(key.clone()).or_insert(0.0) += record.amount;
        *self.stats_summary.entry(key).or_insert(0.0) += record.amount;
    }

    /// `party` in lowercase.
    fn party_group(&self, party: &str) -> Option<(String, SortedBy)> {
        if let Some(group) = self.sorting.payees.get(party) {
            return Some((group.clone(), SortedBy::User));
        }
        if let Some((_, group)) = self.group_matchers.iter().find(|(r, _)| r.is_match(party)) {
            return Some((group.clone(), SortedBy::Rule));
        }
        let group = self.learned.get(&alike_key(party))?;
        Some((group.clone(), SortedBy::Alike))
    }

    /// The item's group, else the party's group, else the party itself.
    fn group(&mut self, record: &Record<'_>, item: Option<&str>) -> String {
        let party = party(record).to_lowercase();
        let party_group = self.party_group(&party).map(|(group, _)| group);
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
        item_group.or(party_group).unwrap_or(party)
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
            saved_groups: self
                .sorting
                .types
                .into_iter()
                .filter(|(_, t)| *t == GroupType::Saved)
                .map(|(group, _)| group)
                .collect(),
            ignored_groups: self.ignored_groups,
        })
    }
}

/// A report split into spending and income, with spending as positive amounts.
pub struct Overview {
    pub months: Vec<MonthYear>,
    /// Groups with more spending than income, largest first.
    pub spending: Vec<GroupRow>,
    /// Groups with more income than spending.
    pub income: Vec<GroupRow>,
    /// Money put aside, less what came back.
    pub saved: Vec<GroupRow>,
    /// Spending of all groups per month and in total.
    pub total: GroupRow,
    /// The largest spending groups, and the rest summed as "other".
    pub chart: Vec<GroupRow>,
}

pub struct GroupRow {
    pub name: String,
    /// One amount per month of `Overview::months`.
    pub months: Vec<f64>,
    pub total: f64,
}

impl Overview {
    pub fn new(result: &Aggregate, chart_groups: usize) -> Self {
        let months: Vec<MonthYear> = result.stats_monthly.iter().map(|(m, _)| *m).collect();
        let sum = |values: &[f64]| values.iter().sum::<f64>();
        let mut spending = Vec::new();
        let mut income = Vec::new();
        let mut saved = Vec::new();
        for (name, values) in &result.stats_grouped {
            let amounts: Vec<f64> = values.iter().map(|(_, v)| *v).collect();
            let is_saved = result.saved_groups.contains(name);
            if !is_saved && sum(&amounts) >= 0.0 {
                income.push(GroupRow {
                    name: name.clone(),
                    total: sum(&amounts),
                    months: amounts,
                });
            } else {
                // Not -v: a month without spending would become -0.
                let spent: Vec<f64> = amounts.iter().map(|v| 0.0 - v).collect();
                let rows = if is_saved { &mut saved } else { &mut spending };
                rows.push(GroupRow {
                    name: name.clone(),
                    total: sum(&spent),
                    months: spent,
                });
            }
        }
        let add = |rows: &[GroupRow]| -> Vec<f64> {
            (0..months.len())
                .map(|i| rows.iter().map(|r| r.months[i]).sum())
                .collect()
        };
        let total_months = add(&spending);
        let total = GroupRow {
            name: "Total spending".into(),
            total: sum(&total_months),
            months: total_months,
        };
        let mut chart: Vec<GroupRow> = spending
            .iter()
            .take(chart_groups)
            .map(|r| GroupRow {
                name: r.name.clone(),
                months: r.months.clone(),
                total: r.total,
            })
            .collect();
        if spending.len() > chart_groups {
            let other = add(&spending[chart_groups..]);
            chart.push(GroupRow {
                name: "other".into(),
                total: sum(&other),
                months: other,
            });
        }
        Overview {
            months,
            spending,
            income,
            saved,
            total,
            chart,
        }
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

/// Fails on a broken regular expression or a group that isn't text.
pub fn check_groups(config: &GroupConfig) -> Result<()> {
    matchers(&config.parties).context("[parties]")?;
    matchers(&config.items).context("[items]")?;
    Ok(())
}

pub fn load_groups(path: &Path) -> Result<GroupConfig> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("Reading {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("Parsing {}", path.display()))
}

/// The groups of the data folder, from `groups.toml` and `sorting.toml`; without them every
/// party is its own group.
fn data_groups(dirs: &Dirs) -> Result<Groups> {
    let path = dirs.data.join("groups.toml");
    let config = if path.exists() {
        load_groups(&path)?
    } else {
        GroupConfig::default()
    };
    Groups::new(config, sorting::load(dirs)?)
}

/// Spending in the database, grouped by `groups`, or by `data/groups.toml` if `None`.
/// `None` if nothing matches the filter.
pub fn spending(
    dirs: &Dirs,
    groups: Option<GroupConfig>,
    filter: &Filter,
) -> Result<Option<Aggregate>> {
    let groups = match groups {
        // The given file decides alone, so the result doesn't depend on clicks in the browser.
        Some(groups) => Groups::new(groups, Sorting::default())?,
        None => data_groups(dirs)?,
    };
    sum_spending(&store::open_db(dirs)?, groups, filter)
}

/// The accounts to choose from, and the spending for the filter, from the same state of
/// the database.
pub fn accounts_and_spending(
    dirs: &Dirs,
    filter: &Filter,
) -> Result<(Vec<String>, Option<Aggregate>)> {
    let groups = data_groups(dirs)?;
    store::read(dirs, |conn| {
        Ok((
            accounts(conn, SPENDING)?,
            sum_spending(conn, groups, filter)?,
        ))
    })
}

/// Payees with similar names that are, or should be, in one group.
pub struct Payee {
    /// The names in lowercase, the one with the most money first.
    pub names: Vec<String>,
    /// Purchases and other payments; a receipt counts once, not once per item.
    pub payments: usize,
    pub cents: i64,
    pub group: Option<(String, SortedBy)>,
    /// The group of payees that share only the first word, for the user to confirm.
    pub suggestion: Option<String>,
}

/// Everything the page for sorting payees shows.
pub struct Payees {
    /// Largest amounts first.
    pub payees: Vec<Payee>,
    /// All groups in use, with their type; `None` is normal spending and income.
    pub groups: BTreeMap<String, Option<GroupType>>,
}

pub fn payees(dirs: &Dirs) -> Result<Payees> {
    let groups = data_groups(dirs)?;
    // Name to payments and cents.
    let mut names: BTreeMap<String, (usize, i64)> = BTreeMap::new();
    store::read(dirs, |conn| {
        let mut receipts = HashSet::new();
        for_each_line(
            conn,
            SPENDING,
            &Filter::default(),
            |record, _, _, receipt| {
                let entry = names.entry(party(&record).to_lowercase()).or_default();
                if receipt.is_none_or(|r| receipts.insert(r.to_string())) {
                    entry.0 += 1;
                }
                entry.1 += (record.amount * 100.0).round() as i64;
            },
        )
    })?;
    Ok(collect_payees(&groups, names))
}

fn collect_payees(groups: &Groups, names: BTreeMap<String, (usize, i64)>) -> Payees {
    let mut all_groups: BTreeMap<String, Option<GroupType>> = BTreeMap::new();
    let in_use = groups.group_matchers.iter().chain(&groups.item_matchers);
    for group in in_use.map(|(_, g)| g).chain(groups.sorting.payees.values()) {
        all_groups.insert(group.clone(), groups.sorting.types.get(group).copied());
    }
    let mut by_first_word: HashMap<&str, BTreeSet<String>> = HashMap::new();
    for name in names.keys() {
        if let (Some(word), Some((group, _))) = (first_word(name), groups.party_group(name)) {
            by_first_word.entry(word).or_default().insert(group);
        }
    }
    // Sorted differently by the user, similar names no longer belong together.
    let disputed: HashSet<String> = groups
        .sorting
        .payees
        .keys()
        .map(|p| alike_key(p))
        .filter(|key| !groups.learned.contains_key(key))
        .collect();
    let mut payees: Vec<Payee> = Vec::new();
    let mut unsorted: HashMap<String, usize> = HashMap::new();
    let mut by_money: Vec<_> = names.iter().collect();
    by_money.sort_by_key(|(_, (_, cents))| -cents.abs());
    for (name, (payments, cents)) in by_money {
        let group = groups.party_group(name);
        let key = alike_key(name);
        if group.is_none() && !key.is_empty() && !disputed.contains(&key) {
            if let Some(i) = unsorted.get(&key) {
                let payee = &mut payees[*i];
                payee.names.push(name.clone());
                payee.payments += payments;
                payee.cents += cents;
                continue;
            }
            unsorted.insert(key, payees.len());
        }
        let suggestion = first_word(name)
            .and_then(|word| by_first_word.get(word))
            .filter(|groups| group.is_none() && groups.len() == 1)
            .and_then(|groups| groups.first().cloned());
        payees.push(Payee {
            names: vec![name.clone()],
            payments: *payments,
            cents: *cents,
            group,
            suggestion,
        });
    }
    payees.sort_by_key(|p| -p.cents.abs());
    Payees {
        payees,
        groups: all_groups,
    }
}

/// A bank line, or a receipt item that counts in place of its bank line.
pub struct Line {
    pub date: NaiveDate,
    pub account: String,
    /// Who was paid, or who paid.
    pub party: String,
    /// The bank line's description, or the item's name.
    pub text: String,
    pub cents: i64,
    /// Empty for plain bank lines, as the items of one receipt can be in several groups.
    pub group: String,
    /// The photo ID of the receipt for this line.
    pub receipt: Option<String>,
}

/// The bank accounts to choose from, and the bank lines as the bank listed them, by date.
pub fn bank_lines(dirs: &Dirs, filter: &Filter) -> Result<(Vec<String>, Vec<Line>)> {
    store::read(dirs, |conn| {
        let mut lines = Vec::new();
        for_each_line(conn, BANK_LINES, filter, |record, account, _, receipt| {
            lines.push(line(&record, account, String::new(), receipt));
        })?;
        Ok((accounts(conn, BANK_LINES)?, lines))
    })
}

/// The accounts to choose from, and the lines behind one group of the spending report, or
/// behind all of them, by date.
pub fn spending_lines(
    dirs: &Dirs,
    filter: &Filter,
    group: Option<&str>,
) -> Result<(Vec<String>, Vec<Line>)> {
    let mut groups = data_groups(dirs)?;
    store::read(dirs, |conn| {
        let mut lines = Vec::new();
        for_each_line(conn, SPENDING, filter, |record, account, item, receipt| {
            let line_group = groups.group(&record, item);
            if group.is_none_or(|g| g == line_group) {
                lines.push(line(&record, account, line_group, receipt));
            }
        })?;
        Ok((accounts(conn, SPENDING)?, lines))
    })
}

fn line(record: &Record<'_>, account: &str, group: String, photo: Option<&str>) -> Line {
    Line {
        date: record.date,
        account: account.to_string(),
        party: party(record).to_string(),
        text: record.description.to_string(),
        cents: (record.amount * 100.0).round() as i64,
        group,
        receipt: photo.map(|photo| photo.split('.').next().unwrap_or(photo).into()),
    }
}

/// The view with receipts in place of the bank lines they explain.
const SPENDING: &str = "spending";
/// The bank lines in the same columns.
const BANK_LINES: &str = "(select s.date, s.account, s.party1, s.party2, s.description as name,
    s.cents, l.receipt_id, null as transfer_to from statement s left join link l on l.statement_id = s.id)";

/// Accounts in the lines; the spending view also has "cash" for cash receipts.
fn accounts(conn: &Connection, lines: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!(
        "select distinct account from {lines} order by account"
    ))?;
    let accounts = stmt.query_map([], |row| row.get(0))?;
    Ok(accounts.collect::<rusqlite::Result<_>>()?)
}

/// Receipt items count in place of the bank lines they explain.
fn sum_spending(
    conn: &Connection,
    mut groups: Groups,
    filter: &Filter,
) -> Result<Option<Aggregate>> {
    let mut count = 0;
    for_each_line(conn, SPENDING, filter, |record, _, item, _| {
        groups.push(record, item);
        count += 1;
    })?;
    if count == 0 {
        return Ok(None);
    }
    groups.aggregate().map(Some)
}

/// Calls `each` with the spending lines that pass the filter, by date, with their account,
/// the item name if the line is a receipt item, and the receipt's photo file.
fn for_each_line(
    conn: &Connection,
    lines: &str,
    filter: &Filter,
    mut each: impl FnMut(Record, &str, Option<&str>, Option<&str>),
) -> Result<()> {
    let mut stmt = conn.prepare(&format!(
        "select s.date, s.account, s.party1, s.party2, s.name, s.cents, r.photo, r.status,
            s.transfer_to
         from {lines} s left join receipt r on r.id = s.receipt_id
         order by s.date",
    ))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        // A cash receipt whose date OCR missed belongs to no month; the receipt list shows it
        // as "(no date)" to correct.
        let Some(date) = row.get::<_, Option<String>>(0)? else {
            continue;
        };
        let date: NaiveDate = date.parse()?;
        let account: String = row.get(1)?;
        if filter.from.is_some_and(|from| date < from)
            || filter.to.is_some_and(|to| date > to)
            || !(filter.accounts.is_empty() || filter.accounts.contains(&account))
        {
            continue;
        }
        // Money moved between two selected accounts is neither spending nor income. With only
        // one of them selected it is, as the other side is out of sight.
        let transfer_to: Option<String> = row.get(8)?;
        if transfer_to.is_some_and(|to| filter.accounts.is_empty() || filter.accounts.contains(&to))
        {
            continue;
        }
        let (party1, party2, name): (String, String, String) =
            (row.get(2)?, row.get(3)?, row.get(4)?);
        let cents: i64 = row.get(5)?;
        let photo: Option<String> = row.get(6)?;
        let record = Record {
            date,
            party1: &party1,
            party2: &party2,
            description: &name,
            amount: cents as f64 / 100.0,
            iban: "",
        };
        // Only a receipt that adds up is split into items; otherwise the name isn't an item's.
        let status: Option<String> = row.get(7)?;
        let item = (status.as_deref() == Some("ok")).then_some(name.as_str());
        each(record, &account, item, photo.as_deref());
    }
    Ok(())
}

/// Sums one bank export directly, without the database.
pub fn statement_file(
    file: &Path,
    format: &ImportConfig,
    groups: GroupConfig,
) -> Result<Aggregate> {
    let mut groups = Groups::new(groups, Sorting::default())?;
    import(file, format, |record| groups.push(record, None))?;
    groups.aggregate()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The chart pairs these values with the months of stats_monthly by position.
    #[test]
    fn group_values_follow_month_order() {
        let mut groups = Groups::new(GroupConfig::default(), Sorting::default()).unwrap();
        for month in [5, 2, 7, 1, 4, 6, 3] {
            groups.push(
                Record {
                    date: NaiveDate::from_ymd_opt(2026, month, 1).unwrap(),
                    party1: "Me",
                    party2: "Bakery",
                    description: "",
                    amount: -(month as f64),
                    iban: "",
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

    /// A click sorts similar names too, until the user sorts one of them differently.
    #[test]
    fn sorts_similar_payees_after_one_click() {
        let config = || toml::from_str("[parties]\n\"rewe\" = \"Food\"\n").unwrap();
        let groups = |clicks: &[(&str, &str)]| {
            let payees = clicks.iter().map(|(p, g)| (p.to_string(), g.to_string()));
            let sorting = Sorting {
                payees: payees.collect(),
                ..Sorting::default()
            };
            Groups::new(config(), sorting).unwrap()
        };
        let found = |groups: &Groups, party: &str| groups.party_group(party);

        let one = groups(&[("baecker huber 0012", "Bakery"), ("rewe city", "Snacks")]);
        let bakery = |by| Some(("Bakery".to_string(), by));
        assert_eq!(found(&one, "baecker huber 0012"), bakery(SortedBy::User));
        assert_eq!(
            found(&one, "baecker huber//musterstadt"),
            bakery(SortedBy::Alike)
        );
        assert_eq!(found(&one, "baecker maier"), None);
        assert_eq!(found(&one, "4711"), None);
        // A click beats a rule for that payee only; the rule stays stronger than similar names.
        assert_eq!(found(&one, "rewe city").unwrap().0, "Snacks");
        assert_eq!(found(&one, "rewe city 12").unwrap().1, SortedBy::Rule);

        let two = groups(&[
            ("baecker huber 0012", "Bakery"),
            ("baecker huber cafe", "Cafe"),
        ]);
        assert_eq!(found(&two, "baecker huber//musterstadt"), None);

        let names = ["baecker huber 1", "baecker maier 1", "baecker maier 2"];
        let names = names.iter().map(|n| (n.to_string(), (1, -100))).collect();
        let listed = collect_payees(&groups(&[("baecker huber 1", "Bakery")]), names).payees;
        let maier = listed.iter().find(|p| p.group.is_none()).unwrap();
        assert_eq!((listed.len(), maier.names.len(), maier.cents), (2, 2, -200));
        assert_eq!(maier.suggestion.as_deref(), Some("Bakery"));
    }

    /// Money put aside isn't needed each month, and getting it back is no income.
    #[test]
    fn keeps_saved_and_ignored_groups_out_of_spending() {
        let sorting = toml::from_str(
            "[payees]\nbank = \"Savings\"\nfriend = \"Lent\"\n\
             [types]\nSavings = \"saved\"\nLent = \"ignored\"\n",
        )
        .unwrap();
        let mut groups = Groups::new(GroupConfig::default(), sorting).unwrap();
        for (month, party, amount) in [
            (1, "Bank", -300.0),
            (2, "Bank", 500.0),
            (2, "Rent", -800.0),
            (3, "Friend", -50.0),
        ] {
            let record = Record {
                date: NaiveDate::from_ymd_opt(2026, month, 1).unwrap(),
                party1: party,
                party2: party,
                description: "",
                amount,
                iban: "",
            };
            groups.push(record, None);
        }
        let result = groups.aggregate().unwrap();
        let overview = Overview::new(&result, 5);
        assert_eq!(overview.total.total, 800.0);
        assert!(overview.income.is_empty());
        assert_eq!(overview.saved[0].months, [300.0, -500.0, 0.0]);
        assert!(result.ignored_groups.contains("Lent"));
        assert_eq!(result.end, NaiveDate::from_ymd_opt(2026, 3, 1).unwrap());
    }

    /// A transfer between own accounts counted as spending of one and income of the other.
    #[test]
    fn leaves_out_transfers_between_selected_accounts() {
        let data = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            data: data.path().to_path_buf(),
            formats: concat!(env!("CARGO_MANIFEST_DIR"), "/../../formats").into(),
            models: "unused".into(),
        };
        let (mine, joint) = ("DE00000000000000000001", "DE00000000000000000002");
        let export = |account: &str, own: &str, lines: &[(&str, &str, &str)]| {
            let mut csv = format!(
                "\"Girokonto\";\"{own}\"\n\"\"\n\"\"\n\"\"\n\"Buchungsdatum\";\"Zahlungspflichtige*r\";\
                 \"Zahlungsempfänger*in\";\"Verwendungszweck\";\"IBAN\";\"Betrag (€)\"\n"
            );
            for (party, iban, amount) in lines {
                csv += &format!(
                    "\"01.11.26\";\"{party}\";\"{party}\";\"x\";\"{iban}\";\"{amount}\"\n"
                );
            }
            crate::statements::create_account(&dirs, account, "dkb_new").unwrap();
            crate::statements::add_statement(&dirs, account, csv.as_bytes()).unwrap();
        };
        export(
            "giro",
            mine,
            &[("Me", joint, "-500,00"), ("Bakery", "DE3", "-4,20")],
        );
        export(
            "joint",
            joint,
            &[("Me", mine, "500,00"), ("Landlord", "DE4", "-450,00")],
        );
        let cents = |accounts: &[&str]| -> Vec<i64> {
            let filter = Filter {
                accounts: accounts.iter().map(|a| a.to_string()).collect(),
                ..Filter::default()
            };
            let (_, lines) = spending_lines(&dirs, &filter, None).unwrap();
            let mut cents: Vec<_> = lines.iter().map(|l| l.cents).collect();
            cents.sort();
            cents
        };
        assert_eq!(cents(&[]), [-45000, -420]);
        assert_eq!(cents(&["giro", "joint"]), [-45000, -420]);
        assert_eq!(cents(&["joint"]), [-45000, 50000]);
        assert_eq!(bank_lines(&dirs, &Filter::default()).unwrap().1.len(), 4);
    }

    #[test]
    fn overview_splits_spending_and_income() {
        let mut groups = Groups::new(GroupConfig::default(), Sorting::default()).unwrap();
        let mut push = |month, party: &str, amount| {
            let date = NaiveDate::from_ymd_opt(2026, month, 1).unwrap();
            let record = Record {
                date,
                party1: party,
                party2: party,
                description: "",
                amount,
                iban: "",
            };
            groups.push(record, None);
        };
        push(1, "Rent", -800.0);
        push(2, "Rent", -800.0);
        push(1, "Bakery", -5.0);
        push(2, "Shop", -3.0);
        push(2, "Shop", 1.0);
        push(1, "Salary", 2000.0);
        let overview = Overview::new(&groups.aggregate().unwrap(), 2);
        let names = |rows: &[GroupRow]| rows.iter().map(|r| r.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&overview.spending), ["rent", "bakery", "shop"]);
        assert_eq!(names(&overview.income), ["salary"]);
        assert_eq!(overview.spending[2].months, [0.0, 2.0]);
        assert_eq!(overview.total.months, [805.0, 802.0]);
        assert_eq!(overview.total.total, 1607.0);
        assert_eq!(names(&overview.chart), ["rent", "bakery", "other"]);
        assert_eq!(overview.chart[2].months, [0.0, 2.0]);
    }
}
