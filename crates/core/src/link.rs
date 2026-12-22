//! Links card receipts to the bank lines that paid them, to show what was bought.

use anyhow::Result;
use chrono::NaiveDate;
use receipt::ShopFormat;
use regex::Regex;
use rusqlite::{params, Connection};
use serde::de::IgnoredAny;
use serde::Deserialize;
use std::collections::HashSet;

/// Card payments are booked on the day of purchase or up to this many days later.
const MAX_BOOKING_DELAY_DAYS: i64 = 3;
/// Corrections for the matching, from `data/links.toml`.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Overrides {
    /// Accepted without effect, so files that still have it can be read.
    #[serde(rename = "cash_withdrawal")]
    _cash_withdrawal: Option<IgnoredAny>,
    /// Receipts that have no bank line, e.g. paid with a card whose statements aren't imported.
    #[serde(default)]
    no_link: Vec<String>,
    #[serde(default)]
    link: Vec<ManualLink>,
}

/// Bank lines have no stable ID, so one is named by account, date and amount.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManualLink {
    /// The start of the receipt's photo file name.
    receipt: String,
    account: String,
    /// A TOML date, written without quotes.
    date: toml::value::Datetime,
    cents: i64,
}

#[derive(Clone)]
pub struct ReceiptRow {
    pub id: i64,
    pub photo: String,
    pub shop_name: String,
    pub date: NaiveDate,
    pub total_cents: i64,
    pub cash: bool,
    /// Finds the shop in a bank line's parties and description.
    pub shop: Regex,
}

pub struct BankLine {
    pub id: i64,
    pub account: String,
    pub date: NaiveDate,
    pub text: String,
    pub cents: i64,
}

pub struct Unlinked {
    pub photo: String,
    pub shop: String,
    pub date: NaiveDate,
    pub total_cents: i64,
}

pub struct LinkSummary {
    pub automatic: usize,
    pub manual: usize,
    /// Card receipts old enough that their bank line should be imported already.
    pub missing: Vec<Unlinked>,
    /// Entries of links.toml that match nothing.
    pub unmatched_overrides: Vec<String>,
}

/// Gives each receipt the unused bank line with the same amount and shop that was booked
/// soonest after it. Receipts are taken in date order, so two equal purchases on different
/// days get one line each.
pub fn match_receipts(
    receipts: &[ReceiptRow],
    lines: &[BankLine],
    used: &mut HashSet<i64>,
) -> Vec<(i64, i64)> {
    let mut receipts: Vec<&ReceiptRow> = receipts.iter().filter(|r| !r.cash).collect();
    receipts.sort_by_key(|r| (r.date, r.id));
    let mut links = Vec::new();
    for receipt in receipts {
        let delay = |line: &BankLine| (line.date - receipt.date).num_days();
        let best = lines
            .iter()
            .filter(|line| {
                !used.contains(&line.id)
                    && line.cents == -receipt.total_cents
                    && (0..=MAX_BOOKING_DELAY_DAYS).contains(&delay(line))
                    && receipt.shop.is_match(&line.text)
            })
            .min_by_key(|line| (delay(line), line.id));
        if let Some(line) = best {
            used.insert(line.id);
            links.push((receipt.id, line.id));
        }
    }
    links
}

/// Fills the link table from the receipts and bank lines in the database.
pub fn link_all(
    conn: &Connection,
    formats: &[ShopFormat],
    overrides: &Overrides,
) -> Result<LinkSummary> {
    let receipts = load_receipts(conn, formats)?;
    let lines = load_lines(conn)?;
    let mut used = HashSet::new();
    let mut manual = Vec::new();
    let mut unmatched_overrides = Vec::new();
    for wanted in &overrides.link {
        let receipt = find_receipt(&receipts, &wanted.receipt);
        let line = lines.iter().find(|l| {
            !used.contains(&l.id)
                && l.account == wanted.account
                && l.date.to_string() == wanted.date.to_string()
                && l.cents == wanted.cents
        });
        match (receipt, line) {
            (Some(receipt), Some(line)) => {
                used.insert(line.id);
                manual.push((receipt.id, line.id));
            }
            _ => unmatched_overrides.push(format!(
                "no receipt '{}' or no unused bank line {} {} {} found",
                wanted.receipt, wanted.account, wanted.date, wanted.cents
            )),
        }
    }

    let excluded: HashSet<i64> = overrides
        .no_link
        .iter()
        .filter_map(|prefix| find_receipt(&receipts, prefix))
        .map(|r| r.id)
        .chain(manual.iter().map(|&(receipt_id, _)| receipt_id))
        .collect();
    let open: Vec<ReceiptRow> = receipts
        .iter()
        .filter(|r| !excluded.contains(&r.id))
        .cloned()
        .collect();
    let automatic = match_receipts(&open, &lines, &mut used);
    for (links, is_manual) in [(&manual, true), (&automatic, false)] {
        for &(receipt_id, line_id) in links {
            conn.execute(
                "insert into link (receipt_id, statement_id, manual) values (?1, ?2, ?3)",
                params![receipt_id, line_id, is_manual],
            )?;
        }
    }
    let linked: HashSet<i64> = automatic
        .iter()
        .map(|&(receipt_id, _)| receipt_id)
        .collect();

    let newest_line = lines.iter().map(|l| l.date).max();
    let missing = open
        .iter()
        .filter(|r| !r.cash && !linked.contains(&r.id))
        .filter(|r| {
            newest_line.is_some_and(|newest| (newest - r.date).num_days() > MAX_BOOKING_DELAY_DAYS)
        })
        .map(|r| Unlinked {
            photo: r.photo.clone(),
            shop: r.shop_name.clone(),
            date: r.date,
            total_cents: r.total_cents,
        })
        .collect();

    Ok(LinkSummary {
        automatic: automatic.len(),
        manual: manual.len(),
        missing,
        unmatched_overrides,
    })
}

/// A prefix that fits several receipts links none, so a typo can't link the wrong one.
fn find_receipt<'r>(receipts: &'r [ReceiptRow], prefix: &str) -> Option<&'r ReceiptRow> {
    let mut found = receipts.iter().filter(|r| r.photo.starts_with(prefix));
    match (found.next(), found.next()) {
        (Some(receipt), None) => Some(receipt),
        _ => None,
    }
}

fn load_receipts(conn: &Connection, formats: &[ShopFormat]) -> Result<Vec<ReceiptRow>> {
    let mut stmt = conn.prepare(
        "select id, photo, shop, date, total_cents, payment from receipt
         where shop is not null and date is not null and total_cents is not null
           and retaken = 0",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, String>(5)?,
        ))
    })?;
    let mut receipts = Vec::new();
    for row in rows {
        let (id, photo, shop, date, total_cents, payment) = row?;
        let pattern = formats
            .iter()
            .find(|f| f.name == shop)
            .and_then(|f| f.bank.clone());
        let pattern = match pattern {
            Some(pattern) => pattern,
            None => Regex::new(&format!("(?i){}", regex::escape(&shop)))?,
        };
        receipts.push(ReceiptRow {
            id,
            photo,
            date: date.parse()?,
            total_cents,
            cash: payment == "cash",
            shop: pattern,
            shop_name: shop,
        });
    }
    Ok(receipts)
}

fn load_lines(conn: &Connection) -> Result<Vec<BankLine>> {
    let mut stmt = conn.prepare(
        "select id, account, date, party1 || ' ' || party2 || ' ' || description, cents
         from statement",
    )?;
    let lines = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, i64>(4)?,
        ))
    })?;
    let mut result = Vec::new();
    for line in lines {
        let (id, account, date, text, cents) = line?;
        result.push(BankLine {
            id,
            account,
            date: date.parse()?,
            text,
            cents,
        });
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, d).unwrap()
    }

    fn receipt(id: i64, shop: &str, date: u32, total_cents: i64, cash: bool) -> ReceiptRow {
        ReceiptRow {
            id,
            photo: format!("{id}.jpg"),
            shop_name: shop.to_string(),
            date: day(date),
            total_cents,
            cash,
            shop: Regex::new(&format!("(?i){shop}")).unwrap(),
        }
    }

    fn line(id: i64, text: &str, date: u32, cents: i64) -> BankLine {
        BankLine {
            id,
            account: "giro".to_string(),
            date: day(date),
            text: text.to_string(),
            cents,
        }
    }

    #[test]
    fn links_by_amount_shop_and_booking_delay() {
        let receipts = [
            // Two equal purchases: each gets the line booked soonest after it.
            receipt(1, "ALDI", 2, 2973, false),
            receipt(2, "ALDI", 3, 2973, false),
            // Same amount at another shop.
            receipt(3, "REWE", 2, 2973, false),
            // Booked too late.
            receipt(4, "ALDI", 10, 500, false),
            // Paid in cash, so the line with the same amount belongs to something else.
            receipt(5, "ALDI", 20, 199, true),
        ];
        let lines = [
            line(10, "Me ALDI SUED Einkauf", 4, -2973),
            line(11, "Me ALDI SUED Einkauf", 3, -2973),
            line(12, "Me ALDI SUED Einkauf", 14, -500),
            line(13, "Me ALDI SUED Einkauf", 20, -199),
        ];
        let links = match_receipts(&receipts, &lines, &mut HashSet::new());
        assert_eq!(links, vec![(1, 11), (2, 10)]);
    }
}
