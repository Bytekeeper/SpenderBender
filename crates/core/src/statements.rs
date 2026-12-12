//! Bank accounts and their statement exports in `data/statements/<account>/`.

use crate::db;
use crate::import::{import, own_iban, ImportConfig};
use crate::store::{self, file_name, list_dirs, list_files, read_toml, Dirs};
use anyhow::{anyhow, bail, Context, Result};
use chrono::NaiveDate;
use rusqlite::Connection;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StatementRow {
    pub date: NaiveDate,
    pub party1: String,
    pub party2: String,
    pub description: String,
    pub cents: i64,
    /// The other side's account number, or empty.
    pub iban: String,
}

#[derive(Deserialize)]
struct AccountConfig {
    /// Name of a bank format file in the formats folder, without `.toml`.
    format: String,
}

/// Reads the bank statements into the database, merging overlapping exports of an account.
pub(crate) fn import_statements(conn: &Connection, dirs: &Dirs) -> Result<usize> {
    let mut count = 0;
    for account in accounts(dirs)? {
        let format = load_bank_format(dirs, &account.format)?;
        let mut files = Vec::new();
        for csv in list_files(&account_dir(dirs, &account.name), &["csv"])? {
            if let Some(iban) = own_iban(&csv, &format)? {
                db::insert_own_iban(conn, &account.name, &iban)?;
            }
            files.push((file_name(&csv), read_statements(&csv, &format)?));
        }
        for (source, row) in merge_overlapping(&files) {
            db::insert_statement(conn, &account.name, source, row)?;
            count += 1;
        }
    }
    Ok(count)
}

pub struct Account {
    pub name: String,
    /// Name of a bank format file in the formats folder, without `.toml`.
    pub format: String,
}

/// A bank export stored for an account.
pub struct StatementFile {
    pub name: String,
    pub lines: usize,
    pub first: Option<NaiveDate>,
    pub last: Option<NaiveDate>,
}

pub fn accounts(dirs: &Dirs) -> Result<Vec<Account>> {
    let statements = dirs.data.join("statements");
    if !statements.exists() {
        return Ok(Vec::new());
    }
    let mut accounts = Vec::new();
    for dir in list_dirs(&statements)? {
        let config: AccountConfig = read_toml(&dir.join("account.toml"))?;
        accounts.push(Account {
            name: file_name(&dir),
            format: config.format,
        });
    }
    Ok(accounts)
}

/// Names of the bank format files, e.g. "dkb_new".
pub fn bank_formats(dirs: &Dirs) -> Result<Vec<String>> {
    Ok(list_files(&dirs.formats, &["toml"])?
        .iter()
        .filter_map(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .collect())
}

fn load_bank_format(dirs: &Dirs, format: &str) -> Result<ImportConfig> {
    read_toml(&dirs.formats.join(format!("{format}.toml")))
}

fn account_dir(dirs: &Dirs, account: &str) -> PathBuf {
    dirs.data.join("statements").join(account)
}

/// The name becomes a folder name and appears in reports, so only simple names are allowed.
pub fn create_account(dirs: &Dirs, name: &str, format: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 40
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if !valid {
        bail!("Use up to 40 lowercase letters, digits, - and _ for the account name");
    }
    // Cash receipts appear in reports as the account "cash".
    if name == "cash" {
        bail!("\"cash\" is reserved for cash receipts");
    }
    if !bank_formats(dirs)?.iter().any(|f| f == format) {
        bail!("Unknown bank format \"{format}\"");
    }
    let dir = account_dir(dirs, name);
    if dir.exists() {
        bail!("The account \"{name}\" exists already");
    }
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("account.toml"), format!("format = \"{format}\"\n"))?;
    Ok(())
}

fn find_account(dirs: &Dirs, name: &str) -> Result<Account> {
    accounts(dirs)?
        .into_iter()
        .find(|a| a.name == name)
        .ok_or_else(|| anyhow!("No account \"{name}\""))
}

pub fn statement_files(dirs: &Dirs, account: &str) -> Result<Vec<StatementFile>> {
    let format = load_bank_format(dirs, &find_account(dirs, account)?.format)?;
    let mut files = Vec::new();
    for path in list_files(&account_dir(dirs, account), &["csv"])? {
        let rows = read_statements(&path, &format)?;
        files.push(StatementFile {
            name: file_name(&path),
            lines: rows.len(),
            first: rows.iter().map(|r| r.date).min(),
            last: rows.iter().map(|r| r.date).max(),
        });
    }
    Ok(files)
}

/// Stores a bank export under its content hash, if the account's format can read it, and
/// updates the database. Overlapping exports are fine: repeated lines count once.
pub fn add_statement(dirs: &Dirs, account: &str, bytes: &[u8]) -> Result<StatementFile> {
    let format_name = find_account(dirs, account)?.format;
    let format = load_bank_format(dirs, &format_name)?;
    let hash: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let path = account_dir(dirs, account).join(format!("{hash}.csv"));
    // Read a temporary copy first, so a file the format can't read is never stored.
    let tmp = path.with_extension("part");
    std::fs::write(&tmp, bytes)?;
    let rows = match read_statements(&tmp, &format) {
        Ok(rows) if !rows.is_empty() => rows,
        Ok(_) => {
            std::fs::remove_file(&tmp)?;
            bail!("The file has no bank lines");
        }
        Err(e) => {
            std::fs::remove_file(&tmp)?;
            // Without the context, which names the temporary file on the server.
            bail!(
                "The bank format \"{format_name}\" can't read this file: {}",
                e.root_cause()
            );
        }
    };
    std::fs::rename(&tmp, &path)?;
    // The file is stored either way; the database is only a cache of the files.
    store::reload_statements(dirs).context(
        "Stored the export, but the overview isn't updated until the next export upload or deletion",
    )?;
    Ok(StatementFile {
        name: file_name(&path),
        lines: rows.len(),
        first: rows.iter().map(|r| r.date).min(),
        last: rows.iter().map(|r| r.date).max(),
    })
}

pub fn delete_statement(dirs: &Dirs, account: &str, file: &str) -> Result<()> {
    // Only names from the listing, so a name like "../x" can't reach other files.
    let path = list_files(
        &account_dir(dirs, &find_account(dirs, account)?.name),
        &["csv"],
    )?
    .into_iter()
    .find(|p| file_name(p) == file)
    .ok_or_else(|| anyhow!("No file \"{file}\" in \"{account}\""))?;
    std::fs::remove_file(path)?;
    store::reload_statements(dirs).context(
        "Deleted the export, but the overview isn't updated until the next export upload or deletion",
    )?;
    Ok(())
}

fn read_statements(path: &Path, config: &ImportConfig) -> Result<Vec<StatementRow>> {
    let mut rows = Vec::new();
    import(path, config, |record| {
        rows.push(StatementRow {
            date: record.date,
            party1: record.party1.to_string(),
            party2: record.party2.to_string(),
            description: record.description.to_string(),
            cents: (record.amount * 100.0).round() as i64,
            iban: record.iban.to_string(),
        })
    })
    .with_context(|| format!("Reading {}", path.display()))?;
    Ok(rows)
}

/// Bank exports for overlapping periods repeat lines, and lines have no unique ID. A line is
/// kept as often as it appears in the one file that has it most often: two equal payments in
/// one export stay two, the same payment in two exports stays one.
fn merge_overlapping(files: &[(String, Vec<StatementRow>)]) -> Vec<(&str, &StatementRow)> {
    let mut kept: HashMap<&StatementRow, usize> = HashMap::new();
    let mut merged = Vec::new();
    for (source, rows) in files {
        let mut in_this_file: HashMap<&StatementRow, usize> = HashMap::new();
        for row in rows {
            let seen = in_this_file.entry(row).or_default();
            *seen += 1;
            let kept = kept.entry(row).or_default();
            if *seen > *kept {
                *kept = *seen;
                merged.push((source.as_str(), row));
            }
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::open_db;

    fn row(day: u32, party: &str, cents: i64) -> StatementRow {
        StatementRow {
            date: NaiveDate::from_ymd_opt(2026, 11, day).unwrap(),
            party1: party.to_string(),
            party2: party.to_string(),
            description: String::new(),
            cents,
            iban: String::new(),
        }
    }

    #[test]
    fn merges_overlapping_exports() {
        let coffee = row(2, "Cafe", -350);
        let files = vec![
            (
                "oct-nov.csv".to_string(),
                vec![row(1, "Aldi", -2973), coffee.clone(), coffee.clone()],
            ),
            (
                "nov.csv".to_string(),
                vec![
                    coffee.clone(),
                    coffee.clone(),
                    coffee.clone(),
                    row(3, "Rewe", -284),
                ],
            ),
        ];
        let merged: Vec<_> = merge_overlapping(&files)
            .into_iter()
            .map(|(_, r)| r.clone())
            .collect();
        // Three coffees: two from the first file, the third only appears in the second.
        assert_eq!(
            merged,
            vec![
                row(1, "Aldi", -2973),
                coffee.clone(),
                coffee.clone(),
                coffee,
                row(3, "Rewe", -284)
            ]
        );
    }

    #[test]
    fn adds_and_deletes_bank_exports() {
        let data = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            data: data.path().to_path_buf(),
            formats: PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../formats")),
            models: PathBuf::from("unused"),
        };
        assert!(create_account(&dirs, "../x", "dkb_new").is_err());
        assert!(create_account(&dirs, "cash", "dkb_new").is_err());
        assert!(create_account(&dirs, "giro", "nope").is_err());
        create_account(&dirs, "giro", "dkb_new").unwrap();
        assert!(create_account(&dirs, "giro", "dkb_new").is_err());

        let header = "\"Girokonto\";\"DE00\"\n\"\"\n\"\"\n\"\"\n\
            \"Buchungsdatum\";\"Wertstellung\";\"Status\";\"Zahlungspflichtige*r\";\"Zahlungsempfänger*in\";\"Verwendungszweck\";\"Umsatztyp\";\"IBAN\";\"Betrag (€)\"\n";
        let rent = "\"01.11.26\";\"01.11.26\";\"Gebucht\";\"Me\";\"Landlord\";\"Miete\";\"Ausgang\";\"DE2\";\"-800,00\"\n";
        let food = "\"03.11.26\";\"03.11.26\";\"Gebucht\";\"Me\";\"Bakery\";\"x\";\"Ausgang\";\"DE3\";\"-4,20\"\n";
        let lines = || -> i64 {
            open_db(&dirs)
                .unwrap()
                .query_row("select count(*) from statement", [], |r| r.get(0))
                .unwrap()
        };

        // A file in another format is refused and not stored.
        assert!(add_statement(&dirs, "giro", b"Datum,Betrag\n01.11.2026,5\n").is_err());
        assert!(statement_files(&dirs, "giro").unwrap().is_empty());

        let first = add_statement(&dirs, "giro", format!("{header}{rent}").as_bytes()).unwrap();
        assert_eq!(first.lines, 1);
        // An overlapping export adds only the new line.
        add_statement(&dirs, "giro", format!("{header}{rent}{food}").as_bytes()).unwrap();
        assert_eq!(statement_files(&dirs, "giro").unwrap().len(), 2);
        assert_eq!(lines(), 2);

        assert!(delete_statement(&dirs, "giro", "../account.toml").is_err());
        delete_statement(&dirs, "giro", &first.name).unwrap();
        assert_eq!(lines(), 2);
        assert_eq!(statement_files(&dirs, "giro").unwrap().len(), 1);
    }
}
