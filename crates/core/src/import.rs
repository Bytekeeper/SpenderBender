//! Reads bank statement exports (CSV) as described by a format file in `formats/`.

use anyhow::{anyhow, bail, Context, Result};
use chrono::NaiveDate;
use csv::ReaderBuilder;
use num_format::{parsing::ParseFormatted, Locale};
use regex::Regex;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Deserialize)]
pub struct ImportConfig {
    skip: Option<usize>,
    comma_delimiter: bool,
    date_format: String,
    number_locale: Option<String>,
    map: BTreeMap<String, String>,
}

/// One bank statement line.
#[derive(Debug)]
pub struct Record<'r> {
    pub date: NaiveDate,
    pub party1: &'r str,
    pub party2: &'r str,
    pub description: &'r str,
    pub amount: f64,
    /// The other side's account number; empty if the bank doesn't export it.
    pub iban: &'r str,
}

pub fn import(file: &Path, config: &ImportConfig, mut taker: impl FnMut(Record)) -> Result<()> {
    let date_format = &config.date_format;
    let number_locale = config
        .number_locale
        .as_deref()
        .map(Locale::from_name)
        .transpose()?
        .unwrap_or(Locale::en);

    let rdr = ReaderBuilder::new()
        .delimiter(if config.comma_delimiter { b',' } else { b';' })
        .flexible(true)
        .has_headers(false)
        .from_path(file)?;
    let records = rdr.into_byte_records();
    let mut records = records.skip(config.skip.unwrap_or(0));
    let header = records
        .next()
        .ok_or_else(|| anyhow!("The file ends before the column headers"))??;
    let field_matchers: Vec<_> = config
        .map
        .iter()
        .flat_map(|(regex, field)| Regex::new(regex).map(|regex| (regex, field)))
        .collect();
    let headers: Vec<_> = header
        .iter()
        .enumerate()
        .flat_map(|(i, hdr)| {
            field_matchers
                .iter()
                .find(|(regex, _)| regex.is_match(&String::from_utf8_lossy(hdr)))
                .map(|(_, field)| (i, field))
        })
        .collect();
    // A missing column would import wrong or empty values, e.g. after the bank changed its export.
    let missing: Vec<_> = config
        .map
        .values()
        .filter(|field| {
            !headers
                .iter()
                .any(|(_, found)| found.as_str() == field.as_str())
        })
        .collect();
    if !missing.is_empty() {
        bail!("No column for {missing:?}. Is it the right bank format?");
    }
    for result in records {
        let result = result?;
        let mut date = None;
        let mut party1 = None;
        let mut party2 = None;
        let mut amount = None;
        let mut description = "".to_string();
        let mut iban = String::new();
        for (index, field) in headers.iter() {
            let value = encoding_rs::UTF_8
                .decode_without_bom_handling(
                    result
                        .get(*index)
                        .ok_or_else(|| anyhow!("Not enough data columns"))?,
                )
                .0;
            match field.as_str() {
                "date" => {
                    date = Some(NaiveDate::parse_from_str(&value, date_format).with_context(
                        || {
                            format!(
                                "Parsing '{}' at '{:?}' - is the format '{:?}' correct?",
                                value,
                                result.position(),
                                date_format
                            )
                        },
                    )?)
                }
                "party1" => party1 = Some(value.to_string()),
                "party2" => party2 = Some(value.to_string()),
                "amount" => {
                    let x = value
                        .split_once(number_locale.decimal())
                        .unwrap_or_else(|| (&value, "0"));
                    let int = x.0;
                    let fract = x.1.split_once(' ').map(|(r, _)| r).unwrap_or(x.1);
                    let whole = int
                        .parse_formatted::<_, i64>(&number_locale)
                        .with_context(|| format!("Parsing '{}' at {:?}", value, result.position()))?
                        .unsigned_abs() as f64;
                    let fraction =
                        fract.parse::<u64>()? as f64 * 10.0_f64.powf(-(fract.len() as f64));
                    // From the text, as "-0" parses to 0, which has no sign.
                    let sign = if value.trim_start().starts_with('-') {
                        -1.0
                    } else {
                        1.0
                    };
                    amount = Some(sign * (whole + fraction))
                }
                "description" => description = value.to_string(),
                "iban" => iban = value.replace(' ', ""),
                "party" => {
                    party1 = Some(value.to_string());
                    party2 = Some(value.to_string());
                }
                _ => unreachable!("Field '{}' does not exist", field),
            }
        }
        let Some(date) = date else {
            bail!("Date missing in '{:?}'", result)
        };
        let Some(party1) = &party1 else {
            bail!("Party 1 missing")
        };
        let Some(party2) = &party2 else {
            bail!("Party 2 missing")
        };
        let Some(amount) = amount else {
            bail!("Amount missing")
        };
        let record = Record {
            date,
            party1,
            party2,
            amount,
            description: &description,
            iban: &iban,
        };
        taker(record);
    }
    Ok(())
}

/// The account's own IBAN, if the export names it above the column headers.
pub fn own_iban(file: &Path, config: &ImportConfig) -> Result<Option<String>> {
    let iban = Regex::new(r"^[A-Z]{2}\d{2}[A-Z0-9]{11,30}$").expect("valid regex");
    let records = ReaderBuilder::new()
        .delimiter(if config.comma_delimiter { b',' } else { b';' })
        .flexible(true)
        .has_headers(false)
        .from_path(file)?
        .into_byte_records();
    for record in records.take(config.skip.unwrap_or(0)) {
        for value in record?.iter() {
            let value = String::from_utf8_lossy(value).replace(' ', "");
            if iban.is_match(&value) {
                return Ok(Some(value));
            }
        }
    }
    Ok(None)
}

/// Loads a bank format file from `formats/`.
pub fn load_format(path: &Path) -> Result<ImportConfig> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("Reading {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("Parsing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "-0,50" has the whole-number part "-0", which is 0 and loses the sign.
    #[test]
    fn keeps_sign_of_amounts_below_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.csv");
        std::fs::write(
            &file,
            "Datum;Name;Betrag\n01.11.2026;Bakery;-0,50\n02.11.2026;Bakery;-1.234,05\n03.11.2026;Refund;0,30\n",
        )
        .unwrap();
        let config: ImportConfig = toml::from_str(
            "comma_delimiter = false\ndate_format = \"%d.%m.%Y\"\nnumber_locale = \"de\"\n\
             [map]\nDatum = \"date\"\nName = \"party\"\nBetrag = \"amount\"\n",
        )
        .unwrap();
        let mut amounts = Vec::new();
        import(&file, &config, |r| amounts.push(r.amount)).unwrap();
        assert_eq!(amounts, [-0.5, -1234.05, 0.3]);
    }
}
