//! Sums spending per group and month. Groups come from the user's clicks and what is
//! learned from them, or from a TOML file given to the command-line reports.

use crate::import::{import, ImportConfig, Record};
use crate::invoices::{self, LineInvoices, Payment};
use crate::learn::{alike_key, payment_key, Example, Learner, Words};
use crate::receipts::Item;
use crate::sorting::{self, GroupType, Sorting};
use crate::{store, Dirs};
use ahash::AHashMap;
use anyhow::{anyhow, Context, Result};
use chrono::{Datelike, NaiveDate};
use regex::Regex;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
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
    /// The user sorted this payment.
    Payment,
    /// The user sorted the payee, by a click or a line in the group file of a report.
    User,
    /// It shares enough words with sorted payments.
    Learned,
    /// Only a guess for the user to confirm; the payment has no group yet.
    Suggested,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sorted {
    pub group: String,
    pub by: SortedBy,
    /// The words a guess comes from, else empty.
    pub because: String,
}

struct Groups {
    sorting: Sorting,
    learner: Learner,
    ignored_groups: BTreeSet<String>,
    group_matchers: Vec<(Regex, String)>,
    parties_without_group: BTreeSet<String>,
    stats_summary: AHashMap<String, f64>,
    stats_monthly: AHashMap<MonthYear, AHashMap<String, f64>>,
    start: NaiveDate,
    end: NaiveDate,
}

impl Groups {
    fn new(config: GroupConfig, sorting: Sorting) -> Result<Self> {
        Ok(Self {
            learner: Learner::default(),
            sorting,
            ignored_groups: Default::default(),
            group_matchers: matchers(&config.parties)?,
            parties_without_group: Default::default(),
            stats_summary: AHashMap::new(),
            stats_monthly: AHashMap::new(),
            start: NaiveDate::MAX,
            end: NaiveDate::MIN,
        })
    }

    /// Learns from all payments, whatever is shown later, so a payment's group doesn't depend
    /// on the filter.
    fn learn(&mut self, conn: &Connection, words: Words) -> Result<()> {
        let mut payees: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for payee in self.sorting.payees.keys() {
            payees.entry(payee.clone()).or_default();
        }
        for_each_spending(conn, &Filter::default(), |line| {
            let keys = payees
                .entry(party(&line.record).to_lowercase())
                .or_default();
            keys.insert(payment_key(line.record.description));
        })?;
        let mut examples = Vec::new();
        for (payee, keys) in &payees {
            let own = self.sorting.payments.get(payee);
            examples.push(Example {
                payee,
                descriptions: keys
                    .iter()
                    .filter(|key| !own.is_some_and(|own| own.contains_key(*key)))
                    .map(String::as_str)
                    .collect(),
                group: self.payee_group(payee),
                single: false,
            });
        }
        for (payee, payments) in &self.sorting.payments {
            for (key, group) in payments {
                examples.push(Example {
                    payee,
                    descriptions: vec![key],
                    group: Some(group),
                    single: true,
                });
            }
        }
        let groups = self.known_groups();
        self.learner = Learner::new(words, &examples, &groups);
        Ok(())
    }

    /// All groups the user sorted something into.
    fn known_groups(&self) -> BTreeSet<String> {
        let payments = self.sorting.payments.values().flat_map(|p| p.values());
        let payees = self.sorting.payees.values();
        payees.chain(payments).cloned().collect()
    }

    fn push(&mut self, record: Record<'_>) {
        // Ignored lines still belong to the period, which the monthly average depends on.
        self.start = self.start.min(record.date);
        self.end = self.end.max(record.date);
        let key = self.group(&record);
        let month = self.stats_monthly.entry(record.date.into()).or_default();
        if self.sorting.types.get(&key) == Some(&GroupType::Ignored) {
            self.ignored_groups.insert(key);
            return;
        }
        *month.entry(key.clone()).or_insert(0.0) += record.amount;
        *self.stats_summary.entry(key).or_insert(0.0) += record.amount;
    }

    /// The group for all payments of a payee, by click or group file. `payee` in lowercase.
    fn payee_group(&self, payee: &str) -> Option<&str> {
        if let Some(group) = self.sorting.payees.get(payee) {
            return Some(group);
        }
        let (_, group) = self
            .group_matchers
            .iter()
            .find(|(r, _)| r.is_match(payee))?;
        Some(group)
    }

    /// `payee` in lowercase.
    fn sorted(&self, payee: &str, bank_text: &str) -> Option<Sorted> {
        let own = self.sorting.payments.get(payee);
        let (group, by) = match own.and_then(|own| own.get(&payment_key(bank_text))) {
            Some(group) => (group.as_str(), SortedBy::Payment),
            None => match self.payee_group(payee) {
                Some(group) => (group, SortedBy::User),
                None => {
                    let guess = self.learner.guess(payee, bank_text)?;
                    let by = if guess.certain {
                        SortedBy::Learned
                    } else {
                        SortedBy::Suggested
                    };
                    return Some(Sorted {
                        group: guess.group,
                        by,
                        because: guess.because,
                    });
                }
            },
        };
        Some(Sorted {
            group: group.to_string(),
            by,
            because: String::new(),
        })
    }

    /// The party's group, else the party itself.
    fn group(&mut self, record: &Record<'_>) -> String {
        let party = party(record).to_lowercase();
        let sorted = self
            .sorted(&party, record.description)
            .filter(|sorted| sorted.by != SortedBy::Suggested);
        match sorted {
            Some(sorted) => sorted.group,
            None => {
                self.parties_without_group.insert(party.clone());
                party
            }
        }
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
    pub accounts: Vec<String>,
}

pub fn load_groups(path: &Path) -> Result<GroupConfig> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("Reading {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("Parsing {}", path.display()))
}

/// The groups the user sorted by clicking, and those learned from them.
fn data_groups(dirs: &Dirs, conn: &Connection) -> Result<Groups> {
    let mut groups = Groups::new(GroupConfig::default(), sorting::load(dirs)?)?;
    groups.learn(conn, Words::load(dirs)?)?;
    Ok(groups)
}

/// Spending in the database, grouped by `groups`, or by the user's clicks if `None`.
/// `None` if nothing matches the filter.
pub fn spending(
    dirs: &Dirs,
    groups: Option<GroupConfig>,
    filter: &Filter,
) -> Result<Option<Aggregate>> {
    let conn = store::open_db(dirs)?;
    let groups = match groups {
        // The given file decides alone, so the result doesn't depend on clicks in the browser.
        Some(groups) => Groups::new(groups, Sorting::default())?,
        None => data_groups(dirs, &conn)?,
    };
    sum_spending(&conn, groups, filter)
}

/// The accounts to choose from, and the spending for the filter, from the same state of
/// the database.
pub fn accounts_and_spending(
    dirs: &Dirs,
    filter: &Filter,
) -> Result<(Vec<String>, Option<Aggregate>)> {
    store::read(dirs, |conn| {
        Ok((
            accounts(conn)?,
            sum_spending(conn, data_groups(dirs, conn)?, filter)?,
        ))
    })
}

/// Payments of a payee, or of payees with similar names, that are or should be in one group.
pub struct Payee {
    /// The names in lowercase, the one with the most money first.
    pub names: Vec<String>,
    /// The bank's text of one of the payments.
    pub text: String,
    pub payments: usize,
    pub cents: i64,
    pub sorted: Option<Sorted>,
    /// The `payment_key`s of these payments.
    pub keys: BTreeSet<String>,
    /// Whether other payments of the payee have another group or none.
    pub split: bool,
}

/// Everything the page for sorting payees shows.
pub struct Payees {
    /// Largest amounts first.
    pub payees: Vec<Payee>,
    /// All groups in use, with their type; `None` is normal spending and income.
    pub groups: BTreeMap<String, Option<GroupType>>,
}

pub fn payees(dirs: &Dirs) -> Result<Payees> {
    store::read(dirs, |conn| {
        let groups = data_groups(dirs, conn)?;
        let mut rows = payments(conn, &groups)?;
        // One row for all payments of a payee that are sorted alike.
        rows = merge(rows, |row| {
            let sorted = row.sorted.as_ref();
            Some((
                row.names[0].clone(),
                sorted.map(|s| (s.group.clone(), s.by as u8)),
            ))
        });
        let mut per_payee: HashMap<String, usize> = HashMap::new();
        for row in &rows {
            *per_payee.entry(row.names[0].clone()).or_default() += 1;
        }
        for row in &mut rows {
            row.split = per_payee[&row.names[0]] > 1;
        }
        // A click on one of the unsorted names sorts similar ones too, unless the user
        // already sorted such names differently.
        rows = merge(rows, |row| {
            let key = alike_key(&row.names[0]);
            let open = row
                .sorted
                .as_ref()
                .is_none_or(|s| s.by == SortedBy::Suggested);
            let group = row.sorted.as_ref().map(|s| s.group.clone());
            (open && !row.split && !key.is_empty() && !groups.learner.knows(&key))
                .then_some((key, group))
        });
        Ok(Payees {
            payees: rows,
            groups: group_types(&groups),
        })
    })
}

/// The payments of one payee, those that differ only in dates and numbers as one.
pub fn payee_payments(dirs: &Dirs, payee: &str) -> Result<Payees> {
    store::read(dirs, |conn| {
        let groups = data_groups(dirs, conn)?;
        let mut payees = payments(conn, &groups)?;
        payees.retain(|p| p.names[0] == payee.to_lowercase());
        Ok(Payees {
            payees,
            groups: group_types(&groups),
        })
    })
}

fn group_types(groups: &Groups) -> BTreeMap<String, Option<GroupType>> {
    let types = &groups.sorting.types;
    let known = groups.known_groups().into_iter();
    known.map(|g| (g.clone(), types.get(&g).copied())).collect()
}

/// One row per payee and `payment_key`, largest amounts first.
fn payments(conn: &Connection, groups: &Groups) -> Result<Vec<Payee>> {
    let mut rows: BTreeMap<(String, String), Payee> = BTreeMap::new();
    for_each_spending(conn, &Filter::default(), |line| {
        let name = party(&line.record).to_lowercase();
        let key = payment_key(line.record.description);
        let row = rows
            .entry((name.clone(), key.clone()))
            .or_insert_with(|| Payee {
                sorted: groups.sorted(&name, line.record.description),
                names: vec![name],
                text: line.record.description.to_string(),
                payments: 0,
                cents: 0,
                keys: BTreeSet::from([key]),
                split: false,
            });
        row.payments += 1;
        row.cents += (line.record.amount * 100.0).round() as i64;
    })?;
    let mut rows: Vec<_> = rows.into_values().collect();
    rows.sort_by_key(|row| -row.cents.abs());
    Ok(rows)
}

/// Joins the rows with the same key; those without one stay as they are.
fn merge<K: std::hash::Hash + Eq>(
    rows: Vec<Payee>,
    key: impl Fn(&Payee) -> Option<K>,
) -> Vec<Payee> {
    let mut merged: Vec<Payee> = Vec::new();
    let mut places: HashMap<K, usize> = HashMap::new();
    for row in rows {
        if let Some(key) = key(&row) {
            if let Some(place) = places.get(&key) {
                let into = &mut merged[*place];
                for name in row.names {
                    if !into.names.contains(&name) {
                        into.names.push(name);
                    }
                }
                into.payments += row.payments;
                into.cents += row.cents;
                into.keys.extend(row.keys);
                continue;
            }
            places.insert(key, merged.len());
        }
        merged.push(row);
    }
    merged.sort_by_key(|row| -row.cents.abs());
    merged
}

/// A bank line with the receipt that explains it.
pub struct Line {
    pub date: NaiveDate,
    pub account: String,
    /// Who was paid, or who paid.
    pub party: String,
    pub text: String,
    pub cents: i64,
    /// Empty on the list of all bank lines.
    pub group: String,
    /// The photo ID of the receipt for this line.
    pub receipt: Option<String>,
    /// What was bought, if the receipt's items add up to its total.
    pub items: Vec<Item>,
    /// The invoices this line paid, or one it may have paid.
    pub invoices: LineInvoices,
}

/// The bank accounts to choose from, and the bank lines as the bank listed them, by date.
pub fn bank_lines(dirs: &Dirs, filter: &Filter) -> Result<(Vec<String>, Vec<Line>)> {
    store::read(dirs, |conn| {
        let mut lines = Vec::new();
        let mut items = receipt_items(conn)?;
        let mut invoices = invoices::by_payment(dirs)?;
        for_each_line(conn, filter, |l| {
            lines.push(line(&l, String::new(), &mut items, &mut invoices));
        })?;
        Ok((accounts(conn)?, lines))
    })
}

/// The accounts to choose from, and the lines behind one group of the spending report, or
/// behind all of them, by date.
pub fn spending_lines(
    dirs: &Dirs,
    filter: &Filter,
    group: Option<&str>,
) -> Result<(Vec<String>, Vec<Line>)> {
    store::read(dirs, |conn| {
        let mut groups = data_groups(dirs, conn)?;
        let mut items = receipt_items(conn)?;
        let mut invoices = invoices::by_payment(dirs)?;
        let mut lines = Vec::new();
        for_each_spending(conn, filter, |l| {
            let line_group = groups.group(&l.record);
            if group.is_none_or(|g| g == line_group) {
                lines.push(line(&l, line_group, &mut items, &mut invoices));
            }
        })?;
        Ok((accounts(conn)?, lines))
    })
}

fn line(
    line: &DbLine<'_>,
    group: String,
    items: &mut HashMap<String, Vec<Item>>,
    invoices: &mut HashMap<Payment, Vec<LineInvoices>>,
) -> Line {
    let record = &line.record;
    let payment = Payment {
        account: line.account.to_string(),
        date: record.date,
        cents: (record.amount * 100.0).round() as i64,
        payee: party(record).to_string(),
    };
    Line {
        invoices: invoices
            .get_mut(&payment)
            .and_then(Vec::pop)
            .unwrap_or_default(),
        date: payment.date,
        account: payment.account,
        party: payment.payee,
        text: record.description.to_string(),
        cents: payment.cents,
        group,
        receipt: line
            .receipt
            .map(|photo| photo.split('.').next().unwrap_or(photo).into()),
        items: line
            .receipt
            .and_then(|photo| items.remove(photo))
            .unwrap_or_default(),
    }
}

/// Items by photo file, of the linked receipts that add up.
fn receipt_items(conn: &Connection) -> Result<HashMap<String, Vec<Item>>> {
    let mut stmt = conn.prepare(
        "select r.photo, i.name, i.cents
         from link l join receipt r on r.id = l.receipt_id join item i on i.receipt_id = r.id
         where r.status = 'ok' order by r.id, i.position",
    )?;
    let mut rows = stmt.query([])?;
    let mut items: HashMap<String, Vec<Item>> = HashMap::new();
    while let Some(row) = rows.next()? {
        items.entry(row.get(0)?).or_default().push(Item {
            name: row.get(1)?,
            cents: row.get(2)?,
        });
    }
    Ok(items)
}

fn accounts(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("select distinct account from statement order by account")?;
    let accounts = stmt.query_map([], |row| row.get(0))?;
    Ok(accounts.collect::<rusqlite::Result<_>>()?)
}

/// Only bank lines count. A receipt proves a purchase, but not whose money paid for it.
fn sum_spending(
    conn: &Connection,
    mut groups: Groups,
    filter: &Filter,
) -> Result<Option<Aggregate>> {
    let mut count = 0;
    for_each_spending(conn, filter, |line| {
        groups.push(line.record);
        count += 1;
    })?;
    if count == 0 {
        return Ok(None);
    }
    groups.aggregate().map(Some)
}

struct DbLine<'a> {
    record: Record<'a>,
    account: &'a str,
    /// The receipt's photo file.
    receipt: Option<&'a str>,
    /// Money moved between two selected accounts.
    transfer: bool,
}

/// The bank lines without transfers, which are neither spending nor income. With only one of
/// the two accounts selected they are, as the other side is out of sight.
fn for_each_spending(
    conn: &Connection,
    filter: &Filter,
    mut each: impl FnMut(DbLine),
) -> Result<()> {
    for_each_line(conn, filter, |line| {
        if !line.transfer {
            each(line);
        }
    })
}

/// Calls `each` with the bank lines that pass the filter, by date.
fn for_each_line(conn: &Connection, filter: &Filter, mut each: impl FnMut(DbLine)) -> Result<()> {
    let mut stmt = conn.prepare(
        "select s.date, s.account, s.party1, s.party2, s.description, s.cents, r.photo,
            (select o.account from own_iban o where o.iban = s.iban and o.account != s.account)
         from statement s
         left join link l on l.statement_id = s.id
         left join receipt r on r.id = l.receipt_id
         order by s.date, s.id",
    )?;
    let selected =
        |account: &String| filter.accounts.is_empty() || filter.accounts.contains(account);
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let date: NaiveDate = row.get::<_, String>(0)?.parse()?;
        let account: String = row.get(1)?;
        if filter.from.is_some_and(|from| date < from)
            || filter.to.is_some_and(|to| date > to)
            || !selected(&account)
        {
            continue;
        }
        let (party1, party2, description): (String, String, String) =
            (row.get(2)?, row.get(3)?, row.get(4)?);
        let cents: i64 = row.get(5)?;
        let photo: Option<String> = row.get(6)?;
        let transfer_to: Option<String> = row.get(7)?;
        each(DbLine {
            record: Record {
                date,
                party1: &party1,
                party2: &party2,
                description: &description,
                amount: cents as f64 / 100.0,
                iban: "",
            },
            account: &account,
            receipt: photo.as_deref(),
            transfer: transfer_to.as_ref().is_some_and(selected),
        });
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
    import(file, format, |record| groups.push(record))?;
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
            groups.push(Record {
                date: NaiveDate::from_ymd_opt(2026, month, 1).unwrap(),
                party1: "Me",
                party2: "Bakery",
                description: "",
                amount: -(month as f64),
                iban: "",
            });
        }
        let result = groups.aggregate().unwrap();
        let months: Vec<u32> = result.stats_monthly.iter().map(|(m, _)| m.month).collect();
        assert_eq!(months, [1, 2, 3, 4, 5, 6, 7]);
        let (_, values) = &result.stats_grouped[0];
        let amounts: Vec<f64> = values.iter().map(|(_, a)| *a).collect();
        assert_eq!(amounts, [-1.0, -2.0, -3.0, -4.0, -5.0, -6.0, -7.0]);
    }

    /// PayPal is one payee for many shops, so its payments need groups of their own.
    #[test]
    fn sorts_payments_of_one_payee_apart() {
        let data = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            data: data.path().to_path_buf(),
            formats: concat!(env!("CARGO_MANIFEST_DIR"), "/../../formats").into(),
            models: "unused".into(),
        };
        let mut csv =
            "\"x\"\n\"\"\n\"\"\n\"\"\n\"Buchungsdatum\";\"Zahlungspflichtige*r\";\"Zahlungsempfänger*in\";\
                       \"Verwendungszweck\";\"IBAN\";\"Betrag (€)\"\n"
                .to_string();
        for (day, shop) in [
            (1, "Kissenwelt"),
            (2, "Kissenwelt"),
            (3, "Lampenwelt"),
            (4, "Teeladen"),
        ] {
            csv += &format!("\"0{day}.11.26\";\"Me\";\"PayPal\";\"47{day}1 Einkauf bei {shop}\";\"\";\"-{day},00\"\n");
        }
        crate::statements::create_account(&dirs, "giro", "dkb_new").unwrap();
        crate::statements::add_statement(&dirs, "giro", csv.as_bytes()).unwrap();
        let sums = || -> Vec<(String, f64)> {
            let result = spending(&dirs, None, &Filter::default()).unwrap().unwrap();
            result.stats_summary
        };
        assert_eq!(sums(), [("paypal".to_string(), -10.0)]);

        let key = payment_key("Einkauf bei Kissenwelt");
        sorting::sort_payments(&dirs, "PayPal", &[&key], "Home").unwrap();
        let home = ("Home".to_string(), -3.0);
        assert_eq!(sums(), [("paypal".to_string(), -7.0), home.clone()]);
        let rows = payees(&dirs).unwrap().payees;
        assert_eq!((rows.len(), rows[0].payments, rows[0].split), (2, 2, true));

        sorting::sort_payee(&dirs, "PayPal", "Online").unwrap();
        assert_eq!(sums(), [("Online".to_string(), -7.0), home]);
        sorting::sort_payments(&dirs, "PayPal", &[&key], "").unwrap();
        assert_eq!(sums(), [("Online".to_string(), -10.0)]);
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
            groups.push(record);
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
            groups.push(record);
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
