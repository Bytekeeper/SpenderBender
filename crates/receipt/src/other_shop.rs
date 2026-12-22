//! Reads receipts of shops without a format, by the words most German receipts share.

use crate::{Item, Payment, Receipt, parse_cents, parse_date};
use chrono::NaiveTime;
use regex::Regex;
use std::sync::LazyLock;

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid regex")
}

static PRICE: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"^€?(?P<price>-?(\d{1,3}(\.\d{3})+,\d\d|\d{1,4}[,.]\d\d)-?)€?[A-Z*]?$")
});
static TOTAL: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)^(total|s\s?u\s?m\s?m\s?e|gesamt(summe|betrag)?|endbetrag|endsumme|zahlbetrag|rechnungsbetrag|betrag|zu zahlen)\b",
    )
});
static GIVEN: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)^((geg\.?|gegeben)\s+)?(bar|bargeld|barzahlung)\b"));
static CHANGE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)^(r(ü|ue|u)ckgeld|wechselgeld|zur(ü|ue|u)ck)\b"));
static CARD: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)\b(girocard|kartenzahlung|kreditkarte|kartennr|ec-?cash|ec-?karte|visa|mastercard|maestro)\b",
    )
});
/// A line that says how many of the item were bought: "2 x 0,49", "1x1 Stueck", "0,712 kg".
static QUANTITY: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)^\d+([,.]\d+)?\s*([x×*]\s*\d|(stk|st|stück|stueck|kg|g|l|m)\b)"));
static NOT_AN_ITEM: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)^(zwischensumme|subtotal|mwst|ust|netto|brutto)\b"));
static DATE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\b(?P<date>\d\d\.\d\d\.(20)?\d\d)\b(\D*\b(?P<time>\d\d:\d\d))?"));

/// None without a total, which also tells a receipt from an upside-down photo.
pub fn parse(text: &str) -> Option<Receipt> {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let amount = |wanted: &Regex| {
        lines
            .iter()
            .filter(|line| wanted.is_match(line))
            .find_map(|line| split_prices(line).1.last().copied())
    };
    let given = amount(&GIVEN).filter(|&cents| cents != 0);
    let change = amount(&CHANGE).map_or(0, i64::abs);
    let printed = amount(&TOTAL);
    let paid = given.map(|given| given - change);

    let items = items(&lines);
    let items_cents: i64 = items.iter().map(|i| i.cents).sum();
    // OCR may misread either of the two; the one the items add up to is right.
    let total = paid.filter(|&p| p == items_cents).or(printed).or(paid)?;

    let when = lines.iter().find_map(|line| {
        let found = DATE.captures(line)?;
        Some((parse_date(&found["date"], "%d.%m.%Y")?, found))
    });
    Some(Receipt {
        shop: lines.iter().find(|l| letters(l) >= 3)?.to_string(),
        date: when.as_ref().map(|(date, _)| *date),
        time: when.and_then(|(_, found)| {
            NaiveTime::parse_from_str(found.name("time")?.as_str(), "%H:%M").ok()
        }),
        payment: if given.is_some() {
            Payment::Cash
        } else if CARD.is_match(text) {
            Payment::Card
        } else {
            Payment::Unknown
        },
        items,
        total_cents: Some(total),
        tax_classes: Vec::new(),
    })
}

fn items(lines: &[&str]) -> Vec<Item> {
    let mut items: Vec<Item> = Vec::new();
    // The line above, and whether it became an item already.
    let mut above: Option<(&str, bool)> = None;
    for &line in lines {
        let (name, prices) = split_prices(line);
        if (TOTAL.is_match(line) || GIVEN.is_match(line)) && !prices.is_empty() {
            break;
        }
        if NOT_AN_ITEM.is_match(line) {
            continue;
        }
        if QUANTITY.is_match(line) {
            let (Some(&cents), Some((above_line, was_item))) = (prices.last(), above) else {
                continue;
            };
            // Unit price and line price: a "price" in the line above was part of the name,
            // such as "1,5l" read as "1,51".
            if was_item && prices.len() > 1 {
                items.pop();
            } else if was_item {
                continue;
            }
            let same = split_prices(above_line);
            let name = if same.1.last() == Some(&cents) {
                same.0
            } else {
                above_line.to_string()
            };
            items.push(item(name, cents));
            above = None;
        } else if let Some(&cents) = prices.last().filter(|_| letters(&name) >= 2) {
            items.push(item(name, cents));
            above = Some((line, true));
        } else if letters(line) >= 3 {
            above = Some((line, false));
        }
    }
    items
}

fn item(name: String, cents: i64) -> Item {
    Item {
        article: None,
        name,
        cents,
        tax_class: None,
    }
}

fn letters(text: &str) -> usize {
    text.chars().filter(|c| c.is_alphabetic()).count()
}

/// Splits the prices off the end of a line. A tax class or currency may follow them.
fn split_prices(line: &str) -> (String, Vec<i64>) {
    let mut words: Vec<&str> = line.split_whitespace().collect();
    let price = |word: &str| PRICE.captures(word).map(|c| parse_cents(&c["price"]));
    let Some(last) = words.iter().rposition(|w| price(w).is_some()) else {
        return (line.to_string(), Vec::new());
    };
    let tail = &words[last + 1..];
    if tail.len() > 2 || tail.iter().any(|w| w.chars().count() > 3) {
        return (line.to_string(), Vec::new());
    }
    words.truncate(last + 1);
    let mut prices = Vec::new();
    while let Some(cents) = words.last().and_then(|w| price(w)) {
        prices.insert(0, cents);
        words.pop();
    }
    while words.last().is_some_and(|w| ["EUR", "€"].contains(w)) {
        words.pop();
    }
    (words.join(" "), prices)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn prices(receipt: &Receipt) -> Vec<(&str, i64)> {
        receipt
            .items
            .iter()
            .map(|i| (i.name.as_str(), i.cents))
            .collect()
    }

    /// OCR misread the total and the "l" of a volume.
    #[test]
    fn reads_a_cash_receipt_with_prices_below_the_names() {
        let receipt = parse(
            "\
Musterladen
Musterstr. 1
12345 Musterstadt
Datum 03.02.2026 10:15:30
Apfelsaft 1,51
2 x 1 Stk 1,20 2,40 1
Brot
1 x 1 Stk 3,10 3,10 1
Total 5.60
BAR 10,00
Rueckgeld 4,50
",
        )
        .unwrap();
        assert_eq!(receipt.shop, "Musterladen");
        assert_eq!(receipt.date, NaiveDate::from_ymd_opt(2026, 2, 3));
        assert_eq!(receipt.time, NaiveTime::from_hms_opt(10, 15, 0));
        assert_eq!(receipt.payment, Payment::Cash);
        assert_eq!(prices(&receipt), [("Apfelsaft 1,51", 240), ("Brot", 310)]);
        assert_eq!(receipt.total_cents, Some(550));
    }

    #[test]
    fn reads_a_card_receipt_with_prices_beside_the_names() {
        let receipt = parse(
            "\
Musterladen
Milch 0,98 A
2 x 0,49
Zwischensumme 0,98
Rabatt -0,10 A
Summe EUR 0,88
girocard 0,88
Rückgeld 0,00
03.02.26 10:15
",
        )
        .unwrap();
        assert_eq!(receipt.payment, Payment::Card);
        assert_eq!(receipt.date, NaiveDate::from_ymd_opt(2026, 2, 3));
        assert_eq!(prices(&receipt), [("Milch", 98), ("Rabatt", -10)]);
        assert!(receipt.is_balanced());
    }

    #[test]
    fn refuses_text_without_a_total() {
        assert!(parse("Musterladen\nMilch 0,98 A\n").is_none());
    }
}
