pub mod ocr;
mod other_shop;

use anyhow::{Context, Result, anyhow};
use chrono::{Datelike, NaiveDate, NaiveTime};
use image::{DynamicImage, ImageDecoder, ImageReader, RgbImage, imageops};
pub use ocr::{Ocr, Reading};
use regex::Regex;
use serde::Deserialize;
use std::path::Path;

/// Layout of one shop's receipts, loaded from a TOML file.
#[derive(Debug, Deserialize)]
pub struct ShopFormat {
    pub name: String,
    /// Matches anywhere in the text if the receipt is from this shop.
    #[serde(with = "serde_regex")]
    pub detect: Regex,
    /// Matches one item line; needs the named groups `name` and `price`, `article` is optional.
    #[serde(with = "serde_regex")]
    pub item: Regex,
    /// Matches a line under an item that belongs to it, e.g. "2 Stk x 0,49"; may capture a
    /// `price` that OCR moved there from the item line.
    #[serde(with = "serde_regex", default)]
    pub sub_line: Option<Regex>,
    /// Matches a line of the tax summary; needs the named groups `class`, `net` and `tax`. The
    /// item pattern then names the tax class of an item with the group `tax`.
    #[serde(with = "serde_regex", default)]
    pub tax_class: Option<Regex>,
    /// Matches the total line; needs the named group `price`. Item lines after it are ignored.
    #[serde(with = "serde_regex")]
    pub total: Regex,
    /// Needs the named group `date`.
    #[serde(with = "serde_regex")]
    pub date: Regex,
    pub date_format: String,
    /// Needs the named group `time` as HH:MM.
    #[serde(with = "serde_regex", default)]
    pub time: Option<Regex>,
    /// Matches anywhere in the text if the receipt was paid by card.
    #[serde(with = "serde_regex", default)]
    pub card: Option<Regex>,
    /// Matches anywhere in the text if the receipt was paid in cash.
    #[serde(with = "serde_regex", default)]
    pub cash: Option<Regex>,
    /// Finds the shop in bank statement lines; without it, the name is searched for, ignoring case.
    #[serde(with = "serde_regex", default)]
    pub bank: Option<Regex>,
}

/// Card payments have a matching bank statement line; cash payments don't.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Payment {
    Card,
    Cash,
    Unknown,
}

#[derive(Debug, PartialEq)]
pub struct Item {
    /// The shop's article number, if it prints one. More stable than the abbreviated name.
    pub article: Option<String>,
    pub name: String,
    pub cents: i64,
    /// The letter of the tax class printed after the price, e.g. 'A' for 7 %.
    pub tax_class: Option<char>,
}

#[derive(Debug)]
pub struct Receipt {
    pub shop: String,
    pub date: Option<NaiveDate>,
    pub time: Option<NaiveTime>,
    pub payment: Payment,
    pub items: Vec<Item>,
    pub total_cents: Option<i64>,
    /// Gross amount per tax class from the tax summary, if the shop prints one.
    pub tax_classes: Vec<(char, i64)>,
}

impl Receipt {
    pub fn items_cents(&self) -> i64 {
        self.items.iter().map(|it| it.cents).sum()
    }

    /// The items add up to the printed total, which makes OCR errors in prices unlikely.
    pub fn is_balanced(&self) -> bool {
        self.total_cents == Some(self.items_cents())
    }

    /// The tax classes whose items add up to the gross amount the tax summary prints.
    fn balanced_tax_classes(&self) -> Vec<char> {
        self.tax_classes
            .iter()
            .filter(|&&(class, cents)| {
                let items: i64 = self
                    .items
                    .iter()
                    .filter(|i| i.tax_class == Some(class))
                    .map(|i| i.cents)
                    .sum();
                items == cents
            })
            .map(|&(class, _)| class)
            .collect()
    }
}

pub fn load_formats(dir: &Path) -> Result<Vec<ShopFormat>> {
    let mut formats = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "toml") {
            let text = std::fs::read_to_string(&path)?;
            formats.push(toml::from_str(&text).with_context(|| format!("{}", path.display()))?);
        }
    }
    Ok(formats)
}

/// Loads a photo upright as far as its EXIF data knows.
pub fn load_photo(path: &Path) -> Result<RgbImage> {
    let mut decoder = ImageReader::open(path)?
        .with_guessed_format()?
        .into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut img = DynamicImage::from_decoder(decoder)?;
    // Phones often store the rotation as metadata instead of rotating the pixels.
    img.apply_orientation(orientation);
    Ok(img.to_rgb8())
}

/// Reads and parses a receipt photo. The OCR text comes back even if parsing fails,
/// so a misread receipt can be fixed by hand, or a format written for a new shop.
pub fn read_receipt(
    ocr: &Ocr,
    photo: &RgbImage,
    formats: &[ShopFormat],
) -> Result<(String, Result<Receipt>)> {
    let reading = ocr.read(photo)?;
    let mut first = (reading.text.clone(), parse(&reading.text, formats));
    if first.1.as_ref().is_ok_and(Receipt::is_balanced) {
        return Ok(first);
    }
    if let Some((text, receipt)) = balancing_alternative(&reading, formats) {
        if receipt.is_balanced() {
            return Ok((text, Ok(receipt)));
        }
        first = (text, Ok(receipt));
    }
    // Straightening can't tell up from down, and phones lying flat often store the wrong rotation.
    let flipped = ocr.read(&imageops::rotate180(photo))?;
    if let Some((text, receipt)) = balancing_alternative(&flipped, formats) {
        return Ok((text, Ok(receipt)));
    }
    match parse(&flipped.text, formats) {
        Ok(receipt) if receipt.is_balanced() || first.1.is_err() => Ok((flipped.text, Ok(receipt))),
        _ => Ok(first),
    }
}

/// OCR loses faint minus signs of refunds and misreads single digits. An alternative reading,
/// with one such change the model saw some chance for, is taken only if that alone makes the
/// items add up, and no other alternative does the same. Failing that, one that alone makes
/// another tax class add up, while all that did still do: a receipt may also miss a line.
pub fn balancing_alternative(
    reading: &Reading,
    formats: &[ShopFormat],
) -> Option<(String, Receipt)> {
    let only = |mut found: Vec<(String, Receipt)>| (found.len() == 1).then(|| found.remove(0));
    let parsed: Vec<(String, Receipt)> = reading
        .alternatives
        .iter()
        .filter_map(|text| Some((text.clone(), parse(text, formats).ok()?)))
        .collect();
    let (balanced, partly): (Vec<_>, Vec<_>) =
        parsed.into_iter().partition(|(_, r)| r.is_balanced());
    if !balanced.is_empty() {
        return only(balanced);
    }
    let before = parse(&reading.text, formats).ok()?.balanced_tax_classes();
    only(
        partly
            .into_iter()
            .filter(|(_, r)| {
                let after = r.balanced_tax_classes();
                after.len() > before.len() && before.iter().all(|c| after.contains(c))
            })
            .collect(),
    )
}

pub fn parse(text: &str, formats: &[ShopFormat]) -> Result<Receipt> {
    let Some(format) = formats.iter().find(|f| f.detect.is_match(text)) else {
        return other_shop::parse(text)
            .ok_or_else(|| anyhow!("No shop format matches this receipt, and it has no total"));
    };
    let matches = |regex: &Option<Regex>| regex.as_ref().is_some_and(|r| r.is_match(text));
    let payment = if matches(&format.card) {
        Payment::Card
    } else if matches(&format.cash) {
        Payment::Cash
    } else {
        Payment::Unknown
    };
    let mut receipt = Receipt {
        shop: format.name.clone(),
        date: None,
        time: None,
        payment,
        items: Vec::new(),
        total_cents: None,
        tax_classes: Vec::new(),
    };
    for line in text.lines().map(str::trim) {
        if receipt.date.is_none()
            && let Some(c) = format.date.captures(line)
        {
            receipt.date = parse_date(&c["date"], &format.date_format);
        }
        if receipt.time.is_none()
            && let Some(c) = format.time.as_ref().and_then(|r| r.captures(line))
        {
            receipt.time = NaiveTime::parse_from_str(&c["time"], "%H:%M").ok();
        }
        if let Some(c) = format.tax_class.as_ref().and_then(|r| r.captures(line))
            && let Some(class) = c["class"].chars().next()
        {
            receipt
                .tax_classes
                .push((class, parse_cents(&c["net"]) + parse_cents(&c["tax"])));
        }
        if receipt.total_cents.is_some() {
            continue;
        }
        if let Some(c) = format.total.captures(line) {
            receipt.total_cents = Some(parse_cents(&c["price"]));
        } else if let Some(c) = format.item.captures(line) {
            receipt.items.push(Item {
                article: c.name("article").map(|a| a.as_str().to_string()),
                name: c["name"].trim().to_string(),
                cents: parse_cents(&c["price"]),
                tax_class: tax_class(&c),
            });
        }
    }
    if let Some(items) = pair_by_order(text, format) {
        let by_line = std::mem::replace(&mut receipt.items, items);
        // A stray unit price can stand in for a missing price and shift all others.
        if !receipt.is_balanced() {
            let by_order = std::mem::replace(&mut receipt.items, by_line);
            if !receipt.is_balanced() {
                receipt.items = by_order;
            }
        }
    }
    Ok(receipt)
}

/// Pairs names and prices by their order instead of their line. OCR puts a price on the line
/// of the next or previous item when the paper is bent, but keeps the order within the name
/// column and within the price column. Only used when both columns have the same length, so a
/// lost name or price can't shift all items after it.
fn pair_by_order(text: &str, format: &ShopFormat) -> Option<Vec<Item>> {
    // A line with only a price, maybe after a stray character and before a tax class.
    let price_only = Regex::new(
        r"^[^\d\s-]?\s*(?P<price>-?\d+[,.‚]{1,2} ?\d\d-?)(\s*(?P<tax>[AB]))?(\s*\S){0,2}$",
    )
    .expect("valid regex");
    let second_article = Regex::new(r"\s(\d{5,})\s+(\pL.*)$").expect("valid regex");
    let mut names: Vec<(Option<String>, String)> = Vec::new();
    let mut prices: Vec<(i64, Option<char>)> = Vec::new();
    // Names after the last price are the receipt's footer, unless a price is still unpaired.
    let mut names_before_last_price = 0;
    let mut started = false;
    for line in text.lines().map(str::trim) {
        if format.total.is_match(line) {
            break;
        }
        let item = format.item.captures(line);
        // A tilted receipt can put the first price on a line of its own, above its name. The
        // tax class tells it from the unit price of a quantity line ("5 x 1,79") that lost its "5 x".
        started |= item.is_some()
            || price_only
                .captures(line)
                .is_some_and(|c| c.name("tax").is_some());
        if !started {
            continue;
        }
        let price = if let Some(c) = format.sub_line.as_ref().and_then(|r| r.captures(line)) {
            c.name("price")
                .map(|p| (parse_cents(p.as_str()), tax_class(&c)))
        } else if let Some(c) = item {
            let article = c.name("article").map(|a| a.as_str().to_string());
            let name = c["name"].trim();
            // OCR joins two name lines when their boxes are tall; the second keeps its article number.
            match second_article.captures(name).filter(|_| article.is_some()) {
                Some(s) => {
                    names.push((article, name[..s.get(0).unwrap().start()].to_string()));
                    names.push((Some(s[1].to_string()), s[2].to_string()));
                }
                None => names.push((article, name.to_string())),
            }
            Some((parse_cents(&c["price"]), tax_class(&c)))
        } else if let Some(c) = price_only.captures(line) {
            Some((parse_cents(&c["price"]), tax_class(&c)))
        } else {
            // Lines like "1" or "0" are OCR noise from the price column, not names.
            if line.chars().filter(|c| c.is_alphabetic()).count() >= 3 {
                match line.split_once(' ') {
                    Some((article, name))
                        if article.len() >= 4 && article.chars().all(|c| c.is_ascii_digit()) =>
                    {
                        names.push((Some(article.to_string()), name.trim().to_string()))
                    }
                    _ => names.push((None, line.to_string())),
                }
            }
            None
        };
        if let Some(price) = price {
            prices.push(price);
            names_before_last_price = names.len();
        }
    }
    names.truncate(names_before_last_price.max(prices.len()));
    if names.is_empty() || names.len() != prices.len() {
        return None;
    }
    Some(
        names
            .into_iter()
            .zip(prices)
            .map(|((article, name), (cents, tax_class))| Item {
                article,
                name,
                cents,
                tax_class,
            })
            .collect(),
    )
}

fn tax_class(captures: &regex::Captures) -> Option<char> {
    captures.name("tax")?.as_str().chars().next()
}

fn parse_date(date: &str, format: &str) -> Option<NaiveDate> {
    let date = NaiveDate::parse_from_str(date, format).ok()?;
    // "%Y" also reads a two-digit year, which some receipt lines print.
    if date.year() < 100 {
        date.with_year(date.year() + 2000)
    } else {
        Some(date)
    }
}

/// Expects exactly two decimals, which the format regexes enforce. Some shops print a
/// discount as "0,50-", so a trailing minus also counts.
fn parse_cents(price: &str) -> i64 {
    let mut digits: String = price.chars().filter(char::is_ascii_digit).collect();
    // Prices never start with a zero and another digit; OCR reads "0,39" as "01,39".
    if digits.len() > 3 && digits.starts_with('0') {
        digits = digits.split_off(digits.len() - 2);
    }
    let cents: i64 = digits.parse().unwrap_or(0);
    if price.contains('-') { -cents } else { cents }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_prices() {
        assert_eq!(parse_cents("1,49"), 149);
        assert_eq!(parse_cents("1.234,56"), 123456);
        assert_eq!(parse_cents("-0,50"), -50);
        assert_eq!(parse_cents("0,50-"), -50);
        assert_eq!(parse_cents("-01,32"), -32);
    }

    fn load_format(name: &str) -> Vec<ShopFormat> {
        let path = format!(
            "{}/../../formats/receipts/{name}.toml",
            env!("CARGO_MANIFEST_DIR")
        );
        vec![toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()]
    }

    fn item(article: Option<&str>, name: &str, cents: i64) -> Item {
        Item {
            article: article.map(str::to_string),
            name: name.to_string(),
            cents,
            tax_class: None,
        }
    }

    /// The count of the deposit is on the line above, and its unit price stands alone.
    #[test]
    fn keeps_a_balanced_list_despite_a_stray_unit_price() {
        let text = "\
ALDI
6× 203648 Wasser 6x1,51 1,74 B
0.25
80000291 Pfand 1,50 B
477171 Chips 200g 1,39 A
K-U-N-D-E-N-B-E-L-E-G
Betrag 4,63 EUR
";
        let receipt = parse(text, &load_format("aldi")).unwrap();
        assert!(receipt.is_balanced());
        let items: Vec<_> = receipt
            .items
            .iter()
            .map(|i| (i.article.as_deref(), i.name.as_str(), i.cents))
            .collect();
        assert_eq!(
            items,
            [
                (Some("203648"), "Wasser 6x1,51", 174),
                (Some("80000291"), "Pfand", 150),
                (Some("477171"), "Chips 200g", 139),
            ]
        );
    }

    #[test]
    fn parses_rewe_sample() {
        let text = "\
REWE
Musterstr. 1
12345 Musterstadt
                     EUR
BANANE CHIQUITA       1,49 B
VOLLMILCH 1L          1,15 B
PFAND 0,25 EURO       0,50 A
  2 Stk x   0,25
RABATT               -0,30 B
--------------------------------------
SUMME           EUR      2,84
Geg. EC-Cash    EUR      2,84
Datum: 21.11.2026
Uhrzeit: 10:15:32 Uhr
";
        let receipt = parse(text, &load_format("rewe")).unwrap();
        assert_eq!(receipt.shop, "REWE");
        assert_eq!(receipt.date, NaiveDate::from_ymd_opt(2026, 11, 21));
        assert_eq!(receipt.time, NaiveTime::from_hms_opt(10, 15, 0));
        assert_eq!(receipt.payment, Payment::Card);
        assert_eq!(receipt.total_cents, Some(284));
        assert_eq!(receipt.items[1], item(None, "VOLLMILCH 1L", 115));
        assert_eq!(receipt.items[3], item(None, "RABATT", -30));
        assert!(receipt.is_balanced());
    }

    /// OCR output of a real dm photo; the "SUMME" line lost a digit, the payment line has it.
    #[test]
    fn parses_dm_ocr_text() {
        let text = "\
dm
dm-drogerie inarkt
Musterstraße 1
12345 Musterstadt
13.06.2026 12:10 D:5F/4 0)0123/4 1234
dmBio Reiswaffeln Himbeere 8M 0,75 2
FF 3J KnusperDonut BaKaZi 60g 1,95 2
D04 A1.Sweatshorts A0 Dino 9,90 1
12345678
S2026 SUNDANCE SoBri-Kinder 7,95 1
Schminktasche creme Ranken mit 4,95 1
SUMME EUR 25,5
VISA EUR -25,50
";
        let receipt = parse(text, &load_format("dm")).unwrap();
        assert_eq!(receipt.date, NaiveDate::from_ymd_opt(2026, 6, 13));
        assert_eq!(receipt.payment, Payment::Card);
        assert_eq!(receipt.total_cents, Some(2550));
        assert_eq!(
            receipt.items[2],
            item(None, "D04 A1.Sweatshorts A0 Dino", 990)
        );
        assert!(receipt.is_balanced());
    }

    /// OCR output of a real REWE photo: a "*" after the tax class, and a missing space before it.
    #[test]
    fn parses_rewe_ocr_text() {
        let text = "\
REWE Markt GmbH
EUR
HAEHNCHEN 12,01 B
BIO SCHLAGSAHNE 1.19 B
BACKMALZ AUS ROG 4.19 B
JA! COLA O. Z 0,98 A
2 Stk x 0,49
PFAND 0, 25 EURO 0,50 A *
2 Stk X 0.25
BIO-GLUEHWEIN 4,49 A
DEUT. GLUEHWEIN 3,99A
SUMME EUR 27,35
Geg. VISA EUR 27,35
20.11.2026 12:20 Bon-Nr.:1234
";
        let receipt = parse(text, &load_format("rewe")).unwrap();
        assert_eq!(receipt.items[4], item(None, "PFAND 0, 25 EURO", 50));
        assert_eq!(receipt.items[6], item(None, "DEUT. GLUEHWEIN", 399));
        assert!(receipt.is_balanced());
    }

    #[test]
    fn takes_an_alternative_only_if_it_alone_balances() {
        let formats = load_format("aldi");
        let receipt = |pfand: &str, milk: &str| {
            format!("ALDI SUD\n1 Pfand {pfand} B\n2 Milch {milk} A\n3 Brot 3,00 A\nSumme 1,00\n")
        };
        let reading = Reading {
            text: receipt("2,50", "0,50"),
            alternatives: vec![receipt("-2,50", "0,50"), receipt("2,50", "-0,50")],
        };
        let (text, fixed) = balancing_alternative(&reading, &formats).unwrap();
        assert_eq!(text, reading.alternatives[0]);
        assert_eq!(fixed.items[0].cents, -250);

        // Both refunds of the same amount balance the sum, so neither is chosen.
        let reading = Reading {
            text: receipt("2,50", "2,50"),
            alternatives: vec![receipt("-2,50", "2,50"), receipt("2,50", "-2,50")],
        };
        assert!(balancing_alternative(&reading, &formats).is_none());
    }

    /// A misread price in tax class A on a receipt that also lost a line in class B: the
    /// receipt can't add up, but class A can.
    #[test]
    fn takes_an_alternative_that_alone_balances_a_tax_class() {
        let formats = load_format("aldi");
        let receipt = |milk: &str, bread: &str| {
            format!(
                "ALDI SUD\n1 Milch {milk} A\n2 Brot {bread} A\n3 Saft 2,00 B\nBetrag 6,49 EUR\n\
                 A 07,0% Netto 3,26 MwSt 0,23\nB 19,0% Netto 2,52 MwSt 0,48\n"
            )
        };
        let reading = Reading {
            text: receipt("2,99", "1,00"),
            alternatives: vec![receipt("2,49", "1,00"), receipt("2,99", "1,40")],
        };
        let (text, fixed) = balancing_alternative(&reading, &formats).unwrap();
        assert_eq!(text, reading.alternatives[0]);
        assert_eq!(fixed.items[0].cents, 249);

        // Two changes would each balance class A, so neither is chosen.
        let reading = Reading {
            text: receipt("2,99", "1,00"),
            alternatives: vec![receipt("2,49", "1,00"), receipt("2,99", "0,50")],
        };
        assert!(balancing_alternative(&reading, &formats).is_none());
    }

    /// Real Aldi OCR lines: a refund lost its minus to the stray-character rule, and "1,69A".
    #[test]
    fn parses_aldi_refund_and_glued_tax_class() {
        let text = "\
ALDI SUD
218608 C02 Verkaufszyl 19,55 B
218609 Soda Star Leerzy -14,00 B
545518 Bri. Burger Lauge 1,69A
Betreg 7,24 EUR
";
        let receipt = parse(text, &load_format("aldi")).unwrap();
        assert_eq!(
            receipt.items[1],
            Item {
                tax_class: Some('B'),
                ..item(Some("218609"), "Soda Star Leerzy", -1400)
            }
        );
        assert_eq!(
            receipt.items[2],
            Item {
                tax_class: Some('A'),
                ..item(Some("545518"), "Bri. Burger Lauge", 169)
            }
        );
        assert!(receipt.is_balanced());
    }

    /// Cash receipts have only the footer date, with a two-digit year.
    #[test]
    fn reads_the_date_of_an_aldi_cash_receipt() {
        let text = "\
ALDI SUD
202694 Fru.-Bu.-Dessert 0,59 A
Summe 0,59
Bar EUR 0,59
*1234 BJ01/002/003 13.11.26 12:30
";
        let receipt = parse(text, &load_format("aldi")).unwrap();
        assert_eq!(receipt.date, NaiveDate::from_ymd_opt(2026, 11, 13));
        assert_eq!(receipt.time, NaiveTime::from_hms_opt(12, 30, 0));
    }

    #[test]
    fn pairs_a_first_price_above_its_name() {
        let text = "\
ALDI SUD
EUR
1.79
19.55 B
218606 CO2 Zylinder -14,00 B
218609 Leerzylinder 0,65 A
606508 Tomaten 606505 Tomalen 0,65 A
229787 Kartoffeln 2,59 A
Betrag 9,44 EUR
";
        let receipt = parse(text, &load_format("aldi")).unwrap();
        let prices: Vec<(&str, i64)> = receipt
            .items
            .iter()
            .map(|i| (i.name.as_str(), i.cents))
            .collect();
        assert_eq!(
            prices,
            [
                ("CO2 Zylinder", 1955),
                ("Leerzylinder", -1400),
                ("Tomaten", 65),
                ("Tomalen", 65),
                ("Kartoffeln", 259),
            ]
        );
    }

    /// Real Aldi OCR lines from a bent receipt: from the second item on, each name got the
    /// price of the line below, one price stands alone, and a name lost its price.
    #[test]
    fn pairs_aldi_prices_by_order() {
        let text = "\
ALDI SUD
166932 Heidelbeeren 300g 3. 99
0, 89 A
191514 Backerbsen 1.69 A
187194 Semmeibrdsel 2,59 A
507411 Bergbauernkäse 1.99 A
507088 Laugen Brioche 0,79 A
229921 Gurke Stk
K-U-N-D-E-N-B-E-L-E-G
Betrag 11,94 EUR
";
        let receipt = parse(text, &load_format("aldi")).unwrap();
        let prices: Vec<(&str, i64)> = receipt
            .items
            .iter()
            .map(|i| (i.name.as_str(), i.cents))
            .collect();
        assert_eq!(
            prices,
            [
                ("Heidelbeeren 300g", 399),
                ("Backerbsen", 89),
                ("Semmeibrdsel", 169),
                ("Bergbauernkäse", 259),
                ("Laugen Brioche", 199),
                ("Gurke Stk", 79),
            ]
        );
        assert_eq!(receipt.items[5].article.as_deref(), Some("229921"));
        assert!(receipt.is_balanced());
    }

    /// OCR output of a real Lidl photo; the date line is from a second photo of the same receipt.
    #[test]
    fn parses_lidl_ocr_text() {
        let text = "\
LiDL
12345 Mustcrstadt Beispie1straBe1
EUR
Kiwi Gold 0,65 x 3 1,95 A
Preisvorteil -0,48
Sahne-Pudding schoko 1,39 A
Bauer Cheesestrings 2,29 x 2 4,58 A
Bioland Butter 2,69 A
HaseInusskerne ganz 3,49 A
Preisvorteil -0,50
Mandeln blanchiert 2,99 A
Preisvorteil -0,50
WaInüsse gemahlen 2,49 A
Zu zahien 18,10
Kreditkarte 18,10
MWSTX MWST + Netto 二 Brutto
7% 1.18 16,92 18,10
Summe 1,18 16,92 18,10
2026-11-24T11:40:00.0002
1234 123456/78 24.11.26 12:40
";
        let receipt = parse(text, &load_format("lidl")).unwrap();
        assert_eq!(receipt.shop, "LIDL");
        assert_eq!(receipt.date, NaiveDate::from_ymd_opt(2026, 11, 24));
        assert_eq!(receipt.time, NaiveTime::from_hms_opt(12, 40, 0));
        assert_eq!(receipt.payment, Payment::Card);
        assert_eq!(receipt.total_cents, Some(1810));
        assert_eq!(receipt.items[0], item(None, "Kiwi Gold", 195));
        assert_eq!(receipt.items[1], item(None, "Preisvorteil", -48));
        assert!(receipt.is_balanced());
    }

    /// OCR output of a real Aldi photo, without the payment terminal details.
    #[test]
    fn parses_aldi_ocr_text() {
        let text = "\
ALDI SUD
Musterstraße 1
12345 Musterstadt
EUR
191682 Pommes Frites 1kg 1,59 A
202730 River Zero 0,49 B
80000291 Pfand 0,25 B
202730 River Zero 0,49 B
80000291 pfand 0,25 B
191430 Laugenbrezeln 1,99 A
480580 Bio-Haferdrink 11 0,90 B
695651 Feucht. Topa 2x70 1,25 B
540971 Bio NL Käsestücke 2,29 A
507411 Bergbauernkäse 2,59 A
166932 Heidelbeeren 300g 4,69 A
651431 Veggie/Vegan Wurst 1,85 A
186912 Trockenbackhefe 0,49 A
166572 Himbeeren 125g 2,29 A
775150 Babybel 200g 2,89 A
523916 Recyc. Topa 8x220 2,55 B
648517 Bio Tofu 400 360g 2,29 A
229921 Gurke Stk 0,59 A
K-U-N-D-E-N-B-E-L-E-G
ALDI SUD 012-003
Bezahlung DKB Visa Debit
Betrag 29,73 EUR
23.11.2026 12:50 T-ID 00000000
APPROVED
XX Zahlung erfolgt **
summ 0 29.73
16 Artikel
VISA EUR 29,73
A 07,0% Netto 22,01 MwSt 1,54
B 19,0% Netto 5,19 MwSt 0.99
";
        let receipt = parse(text, &load_format("aldi")).unwrap();
        assert_eq!(receipt.shop, "ALDI");
        assert_eq!(receipt.date, NaiveDate::from_ymd_opt(2026, 11, 23));
        assert_eq!(receipt.time, NaiveTime::from_hms_opt(12, 50, 0));
        assert_eq!(receipt.payment, Payment::Card);
        assert_eq!(receipt.items.len(), 18);
        assert_eq!(
            receipt.items[0],
            Item {
                tax_class: Some('A'),
                ..item(Some("191682"), "Pommes Frites 1kg", 159)
            }
        );
        assert_eq!(
            receipt.items[8],
            Item {
                tax_class: Some('A'),
                ..item(Some("540971"), "Bio NL Käsestücke", 229)
            }
        );
        assert!(receipt.is_balanced());
        assert_eq!(receipt.balanced_tax_classes(), ['A', 'B']);
    }
}
