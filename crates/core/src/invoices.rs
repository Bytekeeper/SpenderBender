//! Invoices from Paperless, and the bank lines that paid them.

use crate::learn::fold;
use crate::store::{self, read_toml, Dirs};
use anyhow::{bail, Context, Result};
use chrono::NaiveDate;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;

/// A copy of what Paperless has; every fetch replaces it.
const DOCUMENTS: &str = "paperless.json";
const ANSWERS: &str = "invoices.toml";

/// Online shops often send the invoice after the payment, so this counts both ways.
const MAX_DAYS_APART: i64 = 14;
/// A forgotten invoice is paid after one or more reminders.
const MAX_DAYS_LATE: i64 = 120;
const MAX_FEE_CENTS: i64 = 1500;
/// Shops with many payments would otherwise flood the page.
const MAX_LARGER_PAYMENTS: usize = 3;
/// Parts of words count too, such as in "Rechnungsbetrag".
const TOTAL_WORDS: [&str; 5] = ["gesamt", "summe", "total", "betrag", "zu zahlen"];
/// These come after vouchers and advance payments, so they beat a larger total.
const TO_PAY_WORDS: [&str; 3] = ["zahlbetrag", "zahlungsbetrag", "zu zahlen"];
/// Lines with these never have the total, whether taxes are included or not.
const NEVER_TOTAL_WORDS: [&str; 5] = ["zwischensumme", "subtotal", "ersparnis", "gespart", "uvp"];
/// Lines with these have a part of the total, unless they say it is included.
const PART_WORDS: [&str; 8] = [
    "netto",
    "steuerbetrag",
    "zzgl",
    "exkl",
    "mwst",
    "umsatzsteuer",
    "rabatt",
    "gutschein",
];
/// With one of these, a line that also speaks of taxes has the full amount.
const GROSS_WORDS: [&str; 4] = ["brutto", "inkl", "incl", "einschl"];
/// Words in payee names that say nothing about who it is.
const COMMON_WORDS: [&str; 19] = [
    "gmbh",
    "mbh",
    "ag",
    "kg",
    "co",
    "ohg",
    "ug",
    "se",
    "eg",
    "sarl",
    "ltd",
    "inc",
    "und",
    "the",
    "deutschland",
    "germany",
    "europe",
    "sagt",
    "danke",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Document {
    /// The document's number in Paperless.
    pub id: u64,
    pub title: String,
    pub date: NaiveDate,
    pub text: String,
}

pub fn documents(dirs: &Dirs) -> Result<Vec<Document>> {
    let path = dirs.data.join(DOCUMENTS);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let json = std::fs::read(&path)?;
    serde_json::from_slice(&json).with_context(|| format!("Parsing {}", path.display()))
}

pub fn store_documents(dirs: &Dirs, documents: &[Document]) -> Result<()> {
    write_file(dirs, DOCUMENTS, &serde_json::to_vec(documents)?)
}

/// The user's answers, by the document's number.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Answers {
    paid_by: BTreeMap<String, Payment>,
    not_paid_by: BTreeMap<String, Vec<Payment>>,
}

fn answers(dirs: &Dirs) -> Result<Answers> {
    let path = dirs.data.join(ANSWERS);
    if path.exists() {
        read_toml(&path)
    } else {
        Ok(Answers::default())
    }
}

pub struct Invoice {
    pub document: Document,
    /// The largest amount, if there is any.
    pub total: Option<i64>,
    /// The payment, confirmed by the user or found as a clear case.
    pub paid_by: Option<Payment>,
    /// Found without asking the user.
    pub automatic: bool,
    /// Payments to ask the user about; empty once there is `paid_by`.
    pub candidates: Vec<Candidate>,
    /// Number of payments the user said no to.
    pub refused: usize,
}

/// All invoices, newest first.
pub fn list(dirs: &Dirs) -> Result<Vec<Invoice>> {
    Ok(matched(dirs)?.0)
}

/// All invoices, newest first, and the bank lines with what the invoices leave of them.
fn matched(dirs: &Dirs) -> Result<(Vec<Invoice>, Bank)> {
    let mut answers = answers(dirs)?;
    let mut bank = store::read(dirs, Bank::load)?;
    let mut invoices: Vec<Invoice> = Vec::new();
    let mut refused_payments: Vec<Vec<Payment>> = Vec::new();
    for document in documents(dirs)? {
        let id = document.id.to_string();
        let refused = answers.not_paid_by.remove(&id).unwrap_or_default();
        let paid_by = answers.paid_by.remove(&id);
        if let Some(payment) = &paid_by {
            bank.take(payment, &document);
        }
        invoices.push(Invoice {
            total: totals(&document.text).main,
            paid_by,
            automatic: false,
            candidates: Vec::new(),
            refused: refused.len(),
            document,
        });
        refused_payments.push(refused);
    }
    // The clear cases first, so that nobody is asked about their payments.
    for (i, payment) in clear_cases(&bank, &invoices, &refused_payments) {
        bank.take(&payment, &invoices[i].document);
        invoices[i].paid_by = Some(payment);
        invoices[i].automatic = true;
    }
    for (invoice, refused) in invoices.iter_mut().zip(&refused_payments) {
        if invoice.paid_by.is_none() {
            invoice.candidates = bank.candidates(&invoice.document, refused);
        }
    }
    invoices.sort_by_key(|i| std::cmp::Reverse((i.document.date, i.document.id)));
    Ok((invoices, bank))
}

/// The open invoices with a single payment of the same amount and payee, which fits no other
/// open invoice.
fn clear_cases(
    bank: &Bank,
    invoices: &[Invoice],
    refused: &[Vec<Payment>],
) -> Vec<(usize, Payment)> {
    let mut wanted: HashMap<Payment, usize> = HashMap::new();
    let mut single = Vec::new();
    for (i, (invoice, refused)) in invoices.iter().zip(refused).enumerate() {
        if invoice.paid_by.is_some() {
            continue;
        }
        let mut exact = bank.candidates(&invoice.document, refused);
        exact.retain(|c| matches!(c.kind, Kind::Exact | Kind::Refund));
        for candidate in &exact {
            *wanted.entry(candidate.payment.clone()).or_default() += 1;
        }
        if exact.len() == 1 {
            single.push((i, exact.remove(0).payment));
        }
    }
    single.retain(|(_, payment)| wanted[payment] == 1);
    single
}

/// An invoice as it shows at its bank line.
pub struct AtLine {
    pub id: u64,
    pub title: String,
    /// The line paid it; otherwise that is only a suggestion.
    pub paid: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rest {
    /// Paid on top of a single invoice after its date.
    Fee(i64),
    WithoutInvoice(i64),
}

/// What is known about the invoices of a bank line.
#[derive(Default)]
pub struct LineInvoices {
    pub invoices: Vec<AtLine>,
    /// What the invoices leave of the payment.
    pub rest: Option<Rest>,
}

/// The invoices of each bank line; equal payments have one entry each.
pub(crate) fn by_payment(dirs: &Dirs) -> Result<HashMap<Payment, Vec<LineInvoices>>> {
    let (invoices, bank) = matched(dirs)?;
    let mut suggested: HashMap<&Payment, Vec<&Invoice>> = HashMap::new();
    for invoice in &invoices {
        for candidate in &invoice.candidates {
            // A larger payment is too vague to show at every line it could be.
            if !matches!(candidate.kind, Kind::Part { .. }) {
                let found = suggested.entry(&candidate.payment).or_default();
                found.push(invoice);
            }
        }
    }
    let mut found: HashMap<Payment, Vec<LineInvoices>> = HashMap::new();
    for line in &bank.lines {
        let mut at_line = LineInvoices::default();
        let paid = |i: &&Invoice| line.invoices.contains(&i.document.id);
        let paid: Vec<&Invoice> = invoices.iter().filter(paid).collect();
        let suggestion = suggested.get_mut(&line.payment).filter(|_| paid.is_empty());
        let shown = paid.iter().copied().chain(suggestion.and_then(Vec::pop));
        at_line.invoices.extend(shown.map(|i| AtLine {
            id: i.document.id,
            title: i.document.title.clone(),
            paid: i.paid_by.is_some(),
        }));
        if !paid.is_empty() && line.open > 0 {
            let late = paid.len() == 1 && line.payment.date >= paid[0].document.date;
            at_line.rest = Some(if late && line.open <= MAX_FEE_CENTS {
                Rest::Fee(line.open)
            } else {
                Rest::WithoutInvoice(line.open)
            });
        }
        found.entry(line.payment.clone()).or_default().push(at_line);
    }
    Ok(found)
}

/// Saves whether the payment is the one for the invoice.
pub fn answer(dirs: &Dirs, id: u64, payment: Payment, yes: bool) -> Result<()> {
    change(dirs, |answers| {
        // The page may be old, and another invoice may have the payment by now.
        let offered = list(dirs)?.iter().any(|i| {
            let asked = i.candidates.iter().map(|c| &c.payment);
            let found = i.paid_by.iter().filter(|_| i.automatic);
            i.document.id == id && asked.chain(found).any(|p| *p == payment)
        });
        if !offered {
            bail!("This payment is no longer among the suggestions");
        }
        if yes {
            answers.paid_by.insert(id.to_string(), payment);
        } else {
            let refused = answers.not_paid_by.entry(id.to_string()).or_default();
            refused.push(payment);
        }
        Ok(())
    })
}

/// Forgets the answers for the invoice.
pub fn ask_again(dirs: &Dirs, id: u64) -> Result<()> {
    change(dirs, |answers| {
        answers.paid_by.remove(&id.to_string());
        answers.not_paid_by.remove(&id.to_string());
        Ok(())
    })
}

fn change(dirs: &Dirs, edit: impl FnOnce(&mut Answers) -> Result<()>) -> Result<()> {
    // Two quick clicks must not overwrite each other's change.
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let mut answers = answers(dirs)?;
    edit(&mut answers)?;
    write_file(dirs, ANSWERS, toml::to_string(&answers)?.as_bytes())
}

fn write_file(dirs: &Dirs, name: &str, content: &[u8]) -> Result<()> {
    std::fs::create_dir_all(&dirs.data)?;
    let path = dirs.data.join(name);
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, content).with_context(|| format!("Writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// A bank line, named by its content, as bank lines have no stable ID.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Payment {
    pub account: String,
    pub date: NaiveDate,
    pub cents: i64,
    /// Who paid, if the money came in.
    pub payee: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The payee and the amount are in the invoice.
    Exact,
    /// The same, but the money came in.
    Refund,
    /// Paid later to the same payee, with this much on top, e.g. a reminder fee.
    Fee(i64),
    /// Only the amount fits.
    AmountOnly,
    /// A larger payment to the same payee, which may cover several invoices.
    Part {
        /// What this invoice would leave of it.
        rest: i64,
        /// It already has another invoice.
        shared: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub payment: Payment,
    pub kind: Kind,
    /// Only for sorting, up to 100.
    pub likelihood: i64,
}

/// A larger payment is less likely the less of it the invoice covers.
fn likelihood(kind: Kind, total: i64) -> i64 {
    match kind {
        Kind::Exact | Kind::Refund => 100,
        Kind::Part { rest: 0, .. } => 98,
        Kind::Fee(_) => 95,
        Kind::AmountOnly => 90,
        Kind::Part { rest, .. } => 80 * total / (total + rest),
    }
}

struct BankLine {
    payment: Payment,
    description: String,
    /// What the invoices so far leave of the payment.
    open: i64,
    /// The documents it paid.
    invoices: Vec<u64>,
}

/// The bank lines that can pay or refund an invoice, and the words that name the user.
struct Bank {
    lines: Vec<BankLine>,
    own_words: HashSet<String>,
}

impl Bank {
    fn load(conn: &Connection) -> Result<Bank> {
        let mut stmt = conn.prepare(
            "select account, date, cents, party1, party2, description,
                exists (select 1 from own_iban o where o.iban = s.iban and o.account != s.account)
             from statement s order by date, id",
        )?;
        let mut rows = stmt.query([])?;
        let mut bank = Bank {
            lines: Vec::new(),
            own_words: HashSet::new(),
        };
        while let Some(row) = rows.next()? {
            let (payer, payee): (String, String) = (row.get(3)?, row.get(4)?);
            // Money moved between own accounts pays no invoice, but names the user twice.
            if row.get(6)? {
                bank.own_words.extend(words(&payer));
                bank.own_words.extend(words(&payee));
                continue;
            }
            let cents: i64 = row.get(2)?;
            if cents != 0 {
                bank.lines.push(BankLine {
                    payment: Payment {
                        account: row.get(0)?,
                        date: row.get::<_, String>(1)?.parse()?,
                        cents,
                        payee: if cents < 0 { payee } else { payer },
                    },
                    description: row.get(5)?,
                    open: cents.abs(),
                    invoices: Vec::new(),
                });
            }
        }
        Ok(bank)
    }

    /// Uses one such payment for the document.
    fn take(&mut self, payment: &Payment, document: &Document) {
        let Totals { main, all } = totals(&document.text);
        let full = payment.cents.abs();
        let cents = main.filter(|_| !all.contains(&full)).unwrap_or(full);
        let equal = self.lines.iter_mut().filter(|l| l.payment == *payment);
        // Of equal payments, one that is already in use, if enough is left of it.
        if let Some(line) = equal.min_by_key(|l| (l.open < cents, l.open)) {
            line.open = (line.open - cents).max(0);
            line.invoices.push(document.id);
        }
    }

    /// The bank lines that may have paid the invoice. Larger payments come last, and not at all if
    /// there is an exact one.
    fn candidates(&self, document: &Document, refused: &[Payment]) -> Vec<Candidate> {
        let Totals { main, all } = totals(&document.text);
        let Some(total) = main else {
            return Vec::new();
        };
        let text: HashSet<String> = words(&document.text).collect();
        let find = |kind: &dyn Fn(&BankLine, i64) -> Option<Kind>| -> Vec<Candidate> {
            let open = |line: &&BankLine| !refused.contains(&line.payment);
            let found = self.lines.iter().filter(open).filter_map(|line| {
                let days = (line.payment.date - document.date).num_days();
                let kind = kind(line, days)?;
                Some(Candidate {
                    payment: line.payment.clone(),
                    kind,
                    likelihood: likelihood(kind, total),
                })
            });
            found.collect()
        };
        let is_paid = |line: &BankLine| line.payment.cents < 0;
        let same_amount = |line: &BankLine, days: i64| {
            line.invoices.is_empty()
                && days.abs() <= MAX_DAYS_APART
                && all.contains(&line.payment.cents.abs())
        };
        // After a full return both fit, and only the user can tell which one it is.
        let exact = find(&|line, days| {
            let kind = if is_paid(line) {
                Kind::Exact
            } else {
                Kind::Refund
            };
            (same_amount(line, days) && self.named(line, &text)).then_some(kind)
        });
        if !exact.is_empty() {
            return exact;
        }
        let is_fee = |line: &BankLine, days: i64| {
            is_paid(line)
                && line.invoices.is_empty()
                && (1..=MAX_FEE_CENTS).contains(&(line.open - total))
                && (0..=MAX_DAYS_LATE).contains(&days)
        };
        let mut larger = find(&|line, days| {
            let rest = line.open - total;
            let shared = !line.invoices.is_empty();
            (is_paid(line)
                && rest >= 0
                && (rest > 0 || shared)
                && days.abs() <= MAX_DAYS_APART
                && !is_fee(line, days)
                && self.named(line, &text))
            .then_some(Kind::Part { rest, shared })
        });
        let completes = |c: &Candidate| matches!(c.kind, Kind::Part { rest: 0, .. });
        if larger.iter().any(completes) {
            larger.retain(completes);
            return larger;
        }
        larger.sort_by_key(|c| {
            let days = (c.payment.date - document.date).num_days().abs();
            (-c.likelihood, days)
        });
        larger.truncate(MAX_LARGER_PAYMENTS);

        let mut found = find(&|line, days| {
            (is_fee(line, days) && self.named(line, &text)).then_some(Kind::Fee(line.open - total))
        });
        if found.is_empty() {
            found = find(&|line, days| {
                (is_paid(line) && same_amount(line, days)).then_some(Kind::AmountOnly)
            });
        }
        found.extend(larger);
        found
    }

    /// All telling words of the payee are in the text. A single one is too little: towns and
    /// parts of names are in many invoices.
    fn named(&self, line: &BankLine, text: &HashSet<String>) -> bool {
        let payee = &line.payment.payee;
        // PayPal names the shop only in the description.
        let shop = fold(payee)
            .contains("paypal")
            .then(|| line.description.split_once("Einkauf bei "))
            .flatten();
        let name = shop.map_or(payee.as_str(), |(_, shop)| shop);
        let telling: Vec<String> = words(name)
            .filter(|w| !self.own_words.contains(w) && !COMMON_WORDS.contains(&w.as_str()))
            .collect();
        let long = telling.iter().filter(|w| w.len() >= 4);
        if long.clone().next().is_some() {
            return long.clone().all(|w| text.contains(w));
        }
        !telling.is_empty() && telling.iter().all(|w| text.contains(w))
    }
}

/// Lowercase words of at least two letters.
fn words(text: &str) -> impl Iterator<Item = String> {
    fold(text)
        .split(|c: char| !c.is_alphabetic())
        .filter(|w| w.len() >= 2)
        .map(str::to_string)
        .collect::<Vec<_>>()
        .into_iter()
}

struct Totals {
    /// The amount to pay, as far as the text tells.
    main: Option<i64>,
    /// All amounts that a payment of the invoice may have.
    all: HashSet<i64>,
}

/// The amounts on lines that speak of a total, but not of a part of it. Only without any, it is
/// the largest amount: that can also be a list price.
fn totals(text: &str) -> Totals {
    let (mut to_pay, mut largest) = (0, 0);
    let mut all = HashSet::new();
    // A label without an amount, which may follow on the next line.
    let mut label = String::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let folded = fold(line);
        // A line may list net amount, tax and total; the total is the largest.
        let Some(cents) = amounts(line).max() else {
            label = folded;
            continue;
        };
        largest = largest.max(cents);
        let letters = folded.replace("eur", "");
        let bare = !letters.contains(char::is_alphabetic);
        let label = std::mem::take(&mut label);
        let line = if bare { label } else { folded };
        let has = |words: &[&str]| words.iter().any(|w| line.contains(&fold(w)));
        if cents == 0 || has(&NEVER_TOTAL_WORDS) || has(&PART_WORDS) && !has(&GROSS_WORDS) {
            continue;
        }
        if has(&TOTAL_WORDS) {
            all.insert(cents);
        }
        if has(&TO_PAY_WORDS) {
            to_pay = to_pay.max(cents);
        }
    }
    if all.is_empty() && largest > 0 {
        all.insert(largest);
    }
    let main = Some(to_pay).filter(|&cents| cents > 0);
    Totals {
        main: main.or(all.iter().max().copied()),
        all,
    }
}

/// Amounts such as "1.234,56", "12,00" or "12.00".
fn amounts(line: &str) -> impl Iterator<Item = i64> + '_ {
    line.split(|c: char| !c.is_ascii_digit() && c != '.' && c != ',')
        .map(|number| number.trim_matches(['.', ',']))
        .filter_map(|number| {
            let split = number.len().checked_sub(3)?;
            let (whole, decimals) = (number.get(..split)?, number.get(split + 1..)?);
            let decimal_sign = number.as_bytes()[split];
            let mut groups = whole.split('.');
            let first = groups.next()?;
            let thousands: Vec<&str> = groups.collect();
            let valid = !first.is_empty()
                && !first.contains(',')
                && !decimals.contains([',', '.'])
                && thousands.iter().all(|g| g.len() == 3 && !g.contains(','))
                && (thousands.is_empty() || (decimal_sign == b',' && first.len() <= 3))
                && !decimal_sign.is_ascii_digit();
            if !valid {
                return None;
            }
            format!("{first}{}{decimals}", thousands.concat())
                .parse()
                .ok()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    fn line(date: &str, cents: i64, payee: &str, description: &str) -> BankLine {
        BankLine {
            payment: Payment {
                account: "giro".into(),
                date: day(date),
                cents,
                payee: payee.into(),
            },
            description: description.into(),
            open: cents.abs(),
            invoices: Vec::new(),
        }
    }

    fn found(lines: Vec<BankLine>, text: &str) -> Vec<(String, Kind)> {
        let bank = Bank {
            lines,
            own_words: ["erika", "muster"].map(String::from).into(),
        };
        let document = Document {
            id: 1,
            title: "Rechnung".into(),
            date: day("2026-03-10"),
            text: text.into(),
        };
        bank.candidates(&document, &[])
            .into_iter()
            .map(|c| (c.payment.date.to_string(), c.kind))
            .collect()
    }

    const INVOICE: &str = "Lampenwelt Müller GmbH\nErika Muster\n12345 Musterstadt\n\
        Rechnungsdatum 10.03.2026\nStehlampe 100,84 EUR\nMwSt 19,16\nGesamtbetrag 120,00 EUR";

    #[test]
    fn reads_amounts() {
        let read = |text| amounts(text).collect::<Vec<_>>();
        assert_eq!(read("1.234,56 EUR 12,00EUR 7.50 €"), [123456, 1200, 750]);
        assert_eq!(read("10.03.2026 1.234 12345 1,234.56 19,0 %"), [0; 0]);
    }

    #[test]
    fn tells_the_total_from_net_amounts() {
        let read = |text| {
            let Totals { main, all } = totals(text);
            let mut all: Vec<i64> = all.into_iter().collect();
            all.sort();
            (main.unwrap_or(0), all)
        };
        let invoice = "Gesamt netto: 170,00 €\nzzgl. 19 % MwSt: 32,30 €\nZahlungsbetrag: 202,30 €";
        assert_eq!(read(invoice), (20230, vec![20230]));
        // The total stands apart from its label.
        let columns = "Summe netto 170,00\nSteuerbetrag 32,30\nZahlungsbetrag\n202,30";
        assert_eq!(read(columns), (20230, vec![20230]));
        assert_eq!(
            read("Nettobetrag Steuer Bruttobetrag 170,00 32,30 202,30"),
            (20230, vec![20230])
        );
        assert_eq!(read("Gesamtbetrag inkl. MwSt 202,30"), (20230, vec![20230]));
        let voucher = "Gesamtbetrag 202,30\nGutschein 20,00\nZahlbetrag 182,30";
        assert_eq!(read(voucher), (18230, vec![18230, 20230]));
        let list_price = "UVP: 3.899,00\nGesamtersparnis 859,02\nGesamtbetrag: 3.039,98";
        assert_eq!(read(list_price), (303998, vec![303998]));
        assert_eq!(
            read("UVP 60,00\nZwischensumme 55,00\nSumme\n\n50,00 EUR"),
            (5000, vec![5000])
        );
        let subtotal = "Zwischensumme (inkl. USt): 96,88 €\nGesamtsumme (inkl. USt): 85,25 €";
        assert_eq!(read(subtotal), (8525, vec![8525]));
        // Paid in advance.
        assert_eq!(read("Gesamt 50,00\nZu zahlen 0,00"), (5000, vec![5000]));
        assert_eq!(read("Danke"), (0, vec![]));
    }

    #[test]
    fn finds_the_payment_by_amount_and_payee() {
        let lines = vec![
            // Paid in advance, through PayPal.
            line(
                "2026-03-08",
                -12000,
                "PayPal Europe",
                "1/. Lampenwelt, Ihr Einkauf bei Lampenwelt Mueller GmbH",
            ),
            line("2026-03-11", -12000, "Teeladen", "Danke"),
            // Only a part of the name, or only the user's own, is in the invoice.
            line("2026-03-11", -12000, "Backstube Müller", ""),
            line("2026-03-11", -12000, "Erika Muster", "Lampe"),
            line("2026-05-11", -12000, "Lampenwelt Müller", ""),
        ];
        assert_eq!(found(lines, INVOICE), [("2026-03-08".into(), Kind::Exact)]);
    }

    #[test]
    fn finds_a_late_payment_with_a_fee() {
        let lines = vec![
            line("2026-03-01", -12500, "Lampenwelt Müller", ""),
            line("2026-04-20", -12500, "Lampenwelt Müller", "Mahnung"),
            line("2026-04-21", -12500, "Teeladen", ""),
            line("2026-04-22", -14000, "Lampenwelt Müller", ""),
        ];
        assert_eq!(
            found(lines, INVOICE),
            [
                ("2026-04-20".into(), Kind::Fee(500)),
                // Before the invoice it can't be a fee.
                (
                    "2026-03-01".into(),
                    Kind::Part {
                        rest: 500,
                        shared: false
                    }
                ),
            ]
        );
    }

    #[test]
    fn offers_the_nearest_larger_payments_after_the_same_amount() {
        let mut lines = vec![line("2026-03-12", -12000, "Zahlungsdienst", "")];
        for date in [
            "2026-03-01",
            "2026-03-05",
            "2026-03-08",
            "2026-03-09",
            "2026-04-09",
        ] {
            lines.push(line(date, -15999, "Lampenwelt Müller", ""));
        }
        lines.push(line("2026-03-10", -15999, "Teeladen", ""));
        let part = Kind::Part {
            rest: 3999,
            shared: false,
        };
        assert_eq!(
            found(lines, INVOICE),
            [
                ("2026-03-12".into(), Kind::AmountOnly),
                ("2026-03-09".into(), part),
                ("2026-03-08".into(), part),
                ("2026-03-05".into(), part),
            ]
        );
    }

    #[test]
    fn offers_the_larger_payment_first_that_the_invoice_covers_most() {
        let lines = vec![
            line("2026-03-10", -300000, "Lampenwelt Müller", ""),
            line("2026-03-02", -15999, "Lampenwelt Müller", ""),
        ];
        let days: Vec<_> = found(lines, INVOICE).into_iter().map(|f| f.0).collect();
        assert_eq!(days, ["2026-03-02", "2026-03-10"]);
    }

    #[test]
    fn one_payment_can_have_several_invoices() {
        let data = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            data: data.path().to_path_buf(),
            formats: "unused".into(),
            models: "unused".into(),
        };
        store::open_db(&dirs)
            .unwrap()
            .execute(
                "insert into statement (account, source, date, party1, party2, description, cents, iban)
                 values ('giro', 'a.csv', '2026-03-11', 'Erika', 'Lampenwelt Müller', '', -15999, '')",
                [],
            )
            .unwrap();
        let document = |id, text: &str| Document {
            id,
            title: format!("Rechnung {id}"),
            date: day("2026-03-10"),
            text: text.into(),
        };
        let at_line = || {
            let (_, mut lines) = crate::report::bank_lines(&dirs, &Default::default()).unwrap();
            let found = lines.remove(0).invoices;
            let ids: Vec<u64> = found.invoices.iter().map(|i| i.id).collect();
            (ids, found.rest)
        };
        let payment = || line("2026-03-11", -15999, "Lampenwelt Müller", "").payment;
        let first = document(1, INVOICE);
        store_documents(&dirs, std::slice::from_ref(&first)).unwrap();
        assert_eq!(at_line(), (vec![], None));
        answer(&dirs, 1, payment(), true).unwrap();
        assert_eq!(at_line(), (vec![1], Some(Rest::WithoutInvoice(3999))));

        // The rest is only suggested, even if it fits.
        let second = document(2, "Lampenwelt Müller GmbH\nGesamtbetrag 39,99");
        let third = document(3, "Lampenwelt Müller GmbH\nGesamtbetrag 45,00");
        store_documents(&dirs, &[first, second, third]).unwrap();
        let kinds = |id| {
            let invoices = list(&dirs).unwrap();
            let invoice = invoices.into_iter().find(|i| i.document.id == id).unwrap();
            invoice
                .candidates
                .iter()
                .map(|c| c.kind)
                .collect::<Vec<_>>()
        };
        let completes = Kind::Part {
            rest: 0,
            shared: true,
        };
        assert_eq!((kinds(2), kinds(3)), (vec![completes], vec![]));
        answer(&dirs, 2, payment(), true).unwrap();
        assert_eq!(at_line(), (vec![2, 1], None));

        ask_again(&dirs, 1).unwrap();
        assert_eq!(at_line(), (vec![2], Some(Rest::WithoutInvoice(12000))));
    }

    #[test]
    fn offers_the_same_amount_only_as_a_last_resort() {
        let lines = vec![
            line("2026-03-12", -12000, "Zahlungsdienst", ""),
            line("2026-03-12", -11900, "Teeladen", ""),
        ];
        assert_eq!(
            found(lines, INVOICE),
            [("2026-03-12".into(), Kind::AmountOnly)]
        );
        assert!(found(vec![], "no amount").is_empty());
    }

    #[test]
    fn short_payee_names_must_match_as_whole_words() {
        let lines = || vec![line("2026-03-12", -900, "XYZ", "")];
        assert_eq!(found(lines(), "XYZ Markt\nSumme 9,00")[0].1, Kind::Exact);
        assert_eq!(found(lines(), "Axyzb\nSumme 9,00")[0].1, Kind::AmountOnly);
    }

    #[test]
    fn finds_a_refund() {
        let refund = || line("2026-03-15", 12000, "Lampenwelt Müller", "");
        let larger = line("2026-03-10", -300000, "Lampenwelt Müller", "");
        let day = String::from("2026-03-15");
        assert_eq!(
            found(vec![larger, refund()], INVOICE),
            [(day.clone(), Kind::Refund)]
        );
        // A full return: the document can be the invoice or the credit note.
        let paid = line("2026-03-11", -12000, "Lampenwelt Müller", "");
        assert_eq!(
            found(vec![paid, refund()], INVOICE),
            [("2026-03-11".into(), Kind::Exact), (day, Kind::Refund)]
        );
        // Money from others, or another amount, is no refund.
        let others = vec![
            line("2026-03-15", 12000, "Teeladen", ""),
            line("2026-03-15", 12500, "Lampenwelt Müller", ""),
        ];
        assert_eq!(found(others, INVOICE), []);
    }

    #[test]
    fn links_a_refund_to_the_incoming_line() {
        let data = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            data: data.path().to_path_buf(),
            formats: "unused".into(),
            models: "unused".into(),
        };
        store::open_db(&dirs)
            .unwrap()
            .execute_batch(
                "insert into statement (account, source, date, party1, party2, description, cents, iban)
                 values ('giro', 'a.csv', '2026-03-10', 'Erika', 'Lampenwelt Müller', '', -300000, ''),
                        ('giro', 'a.csv', '2026-03-15', 'Lampenwelt Müller', 'Erika', '', 12000, '')",
            )
            .unwrap();
        let document = Document {
            id: 1,
            title: "Erstattung".into(),
            date: day("2026-03-14"),
            text: INVOICE.into(),
        };
        store_documents(&dirs, &[document]).unwrap();
        let (_, lines) = crate::report::bank_lines(&dirs, &Default::default()).unwrap();
        let at_line = lines.iter().map(|l| {
            let paid = l.invoices.invoices.iter().map(|i| i.paid).collect();
            (l.cents, paid, l.invoices.rest)
        });
        let at_line: Vec<(i64, Vec<bool>, Option<Rest>)> = at_line.collect();
        assert_eq!(
            at_line,
            [(-300000, vec![], None), (12000, vec![true], None)]
        );
    }

    /// Two equal payments and two equal invoices, as from a monthly fee.
    #[test]
    fn keeps_the_answers() {
        let data = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            data: data.path().to_path_buf(),
            formats: "unused".into(),
            models: "unused".into(),
        };
        let conn = store::open_db(&dirs).unwrap();
        for day in ["2026-03-11", "2026-03-12"] {
            conn.execute(
                "insert into statement (account, source, date, party1, party2, description, cents, iban)
                 values ('giro', 'a.csv', ?1, 'Erika', 'Lampenwelt Müller', '', -12000, '')",
                [day],
            )
            .unwrap();
        }
        let document = |id| Document {
            id,
            title: format!("Rechnung {id}"),
            date: day("2026-03-10"),
            text: INVOICE.into(),
        };
        store_documents(&dirs, &[document(1), document(2)]).unwrap();
        let state = || {
            let invoices = list(&dirs).unwrap();
            let days = |c: &Vec<Candidate>| -> Vec<u32> {
                c.iter()
                    .map(|c| chrono::Datelike::day(&c.payment.date))
                    .collect()
            };
            let state = invoices.iter().map(|i| {
                let paid = i.paid_by.as_ref().map(|p| chrono::Datelike::day(&p.date));
                (i.document.id, paid, i.automatic, days(&i.candidates))
            });
            state.collect::<Vec<_>>()
        };
        let payment = |date| line(date, -12000, "Lampenwelt Müller", "").payment;
        let unclear = [
            (2, None, false, vec![11, 12]),
            (1, None, false, vec![11, 12]),
        ];
        assert_eq!(state(), unclear);

        // The answer for one makes the other a clear case.
        answer(&dirs, 1, payment("2026-03-11"), true).unwrap();
        assert_eq!(
            state(),
            [(2, Some(12), true, vec![]), (1, Some(11), false, vec![])]
        );
        let (_, lines) = crate::report::bank_lines(&dirs, &Default::default()).unwrap();
        let titles: Vec<_> = lines
            .iter()
            .map(|l| {
                l.invoices
                    .invoices
                    .first()
                    .map(|i| (i.title.as_str(), i.paid))
            })
            .collect();
        assert_eq!(
            titles,
            [Some(("Rechnung 1", true)), Some(("Rechnung 2", true))]
        );
        // Taken by now.
        assert!(answer(&dirs, 2, payment("2026-03-11"), true).is_err());

        // The user can refuse what was found automatically.
        answer(&dirs, 2, payment("2026-03-12"), false).unwrap();
        assert_eq!(
            state(),
            [(2, None, false, vec![]), (1, Some(11), false, vec![])]
        );

        // Two invoices for one payment are unclear.
        ask_again(&dirs, 1).unwrap();
        ask_again(&dirs, 2).unwrap();
        conn.execute("delete from statement where date = '2026-03-12'", [])
            .unwrap();
        assert_eq!(
            state(),
            [(2, None, false, vec![11]), (1, None, false, vec![11])]
        );
    }
}
