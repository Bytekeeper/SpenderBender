//! The data folder holds the sources; the database is derived from it.
//!
//! ```text
//! data/
//!   spenben.sqlite                 the database (cache)
//!   receipts/<sha256>.jpg          photo (source)
//!   receipts/<sha256>.txt          hand-corrected text (source, wins over OCR)
//!   receipts/<sha256>.ocr.txt      OCR text (cache)
//!   statements/<account>/account.toml   format = "dkb_new"
//!   statements/<account>/*.csv     bank exports (source)
//!   links.toml                     corrections for linking receipts to bank lines (source)
//! ```

use crate::import::{import, ImportConfig};
use crate::{db, link};
use anyhow::{anyhow, bail, Context, Result};
use chrono::NaiveDate;
use receipt::{Ocr, Receipt, ShopFormat};
use rusqlite::Connection;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

const DB_FILE: &str = "spenben.sqlite";
const PHOTO_EXTENSIONS: [&str; 3] = ["jpg", "jpeg", "png"];

#[derive(Clone)]
pub struct Dirs {
    /// Data folder with receipts/, statements/ and the database.
    pub data: PathBuf,
    /// Folder with the bank formats and receipts/ shop formats.
    pub formats: PathBuf,
    /// Folder with the OCR model files.
    pub models: PathBuf,
}

pub struct Rebuilt {
    /// Number of receipts per status: ok, unbalanced, unparsed.
    pub receipts: BTreeMap<String, usize>,
    pub statement_lines: usize,
    pub links: link::LinkSummary,
}

pub enum ReceiptState {
    /// Stored, but not read yet.
    Pending,
    Read(db::ReceiptSummary),
}

pub struct StoredReceipt {
    /// File name in receipts/.
    pub photo: String,
    /// "manual" if the text comes from a hand-corrected .txt file, else "ocr".
    pub text_source: &'static str,
    pub text: String,
    pub parsed: Result<Receipt>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StatementRow {
    pub date: NaiveDate,
    pub party1: String,
    pub party2: String,
    pub description: String,
    pub cents: i64,
}

#[derive(Deserialize)]
struct AccountConfig {
    /// Name of a bank format file in the formats folder, without `.toml`.
    format: String,
}

/// Recreates the database from the data folder.
pub fn rebuild(dirs: &Dirs, reread: bool) -> Result<Rebuilt> {
    std::fs::create_dir_all(&dirs.data)?;
    let tmp = dirs.data.join(format!("{DB_FILE}.tmp"));
    if tmp.exists() {
        std::fs::remove_file(&tmp)?;
    }
    let mut conn = db::open(&tmp)?.context("New database has an old version")?;
    let tx = conn.transaction()?;

    let formats = receipt::load_formats(&dirs.formats.join("receipts"))?;
    let mut ocr = None;
    let mut status_counts = BTreeMap::new();
    for photo in list_files(&dirs.data.join("receipts"), &PHOTO_EXTENSIONS)? {
        let stored = read_photo(&photo, &formats, &dirs.models, &mut ocr, reread)?;
        let status = match &stored.parsed {
            Ok(r) if r.is_balanced() => "ok",
            Ok(_) => "unbalanced",
            Err(_) => "unparsed",
        };
        *status_counts.entry(status.to_string()).or_default() += 1;
        db::put_receipt(&tx, &stored)?;
    }

    let statement_count = import_statements(&tx, dirs)?;
    let links = link_all(&tx, dirs, &formats)?;

    tx.commit()?;
    drop(conn);
    std::fs::rename(&tmp, dirs.data.join(DB_FILE))?;
    Ok(Rebuilt {
        receipts: status_counts,
        statement_lines: statement_count,
        links,
    })
}

/// Reads the bank statements into the database, merging overlapping exports of an account.
fn import_statements(conn: &Connection, dirs: &Dirs) -> Result<usize> {
    let mut count = 0;
    for account in accounts(dirs)? {
        let format = load_bank_format(dirs, &account.format)?;
        let mut files = Vec::new();
        for csv in list_files(&account_dir(dirs, &account.name), &["csv"])? {
            files.push((file_name(&csv), read_statements(&csv, &format)?));
        }
        for (source, row) in merge_overlapping(&files) {
            db::insert_statement(conn, &account.name, source, row)?;
            count += 1;
        }
    }
    Ok(count)
}

/// Links receipts to bank lines from scratch; with `links.toml` corrections if there are any.
fn link_all(conn: &Connection, dirs: &Dirs, formats: &[ShopFormat]) -> Result<link::LinkSummary> {
    let overrides_file = dirs.data.join("links.toml");
    let overrides = if overrides_file.exists() {
        read_toml(&overrides_file)?
    } else {
        Default::default()
    };
    conn.execute_batch("delete from link; delete from cash_use; update statement set cash = 0;")?;
    link::link_all(conn, formats, &overrides)
}

/// Reads the bank statements again and links the receipts anew. Unlike `rebuild`, it keeps
/// the receipts, whose photos may take seconds each to read.
pub fn reload_statements(dirs: &Dirs) -> Result<link::LinkSummary> {
    let formats = receipt::load_formats(&dirs.formats.join("receipts"))?;
    let mut conn = open_db(dirs)?;
    let tx = conn.transaction()?;
    // Deleting the lines also deletes their links.
    tx.execute("delete from statement", [])?;
    import_statements(&tx, dirs)?;
    let links = link_all(&tx, dirs, &formats)?;
    tx.commit()?;
    Ok(links)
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
    reload_statements(dirs)?;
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
    reload_statements(dirs)?;
    Ok(())
}

/// Stores a photo under its content hash and returns its path. Storing the same photo twice
/// does no harm.
pub fn store_photo(dirs: &Dirs, bytes: &[u8], extension: &str) -> Result<PathBuf> {
    let extension = extension.to_lowercase();
    if !PHOTO_EXTENSIONS.contains(&extension.as_str()) {
        bail!("Unsupported photo type '{extension}'");
    }
    let hash: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let receipts = dirs.data.join("receipts");
    std::fs::create_dir_all(&receipts)?;
    let path = receipts.join(format!("{hash}.{extension}"));
    if !path.exists() {
        // Write under another name first, so the server never reads a half-written photo.
        let tmp = path.with_extension("part");
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, &path)?;
    }
    Ok(path)
}

/// Reads a stored photo and puts it into the database, replacing an earlier reading.
pub fn process_photo(dirs: &Dirs, ocr: &mut Option<Ocr>, path: &Path) -> Result<StoredReceipt> {
    let formats = receipt::load_formats(&dirs.formats.join("receipts"))?;
    let stored = read_photo(path, &formats, &dirs.models, ocr, false)?;
    let mut conn = open_db(dirs)?;
    let tx = conn.transaction()?;
    db::put_receipt(&tx, &stored)?;
    // The new receipt may explain a bank line or a cash withdrawal.
    link_all(&tx, dirs, &formats)?;
    tx.commit()?;
    Ok(stored)
}

/// Reads a stored photo unless it is in the database already, e.g. because it was sent twice.
pub fn process_if_new(
    dirs: &Dirs,
    ocr: &mut Option<Ocr>,
    path: &Path,
) -> Result<Option<StoredReceipt>> {
    if db::receipt_summary(&open_db(dirs)?, &file_name(path))?.is_some() {
        return Ok(None);
    }
    process_photo(dirs, ocr, path).map(Some)
}

/// The ID the app knows a photo by: its content hash.
pub fn photo_id(path: &Path) -> String {
    path.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

pub fn receipt_state(dirs: &Dirs, path: &Path) -> Result<ReceiptState> {
    Ok(
        match db::receipt_summary(&open_db(dirs)?, &file_name(path))? {
            Some(summary) => ReceiptState::Read(summary),
            None => ReceiptState::Pending,
        },
    )
}

/// Finds a stored photo by its content hash.
pub fn find_photo(dirs: &Dirs, hash: &str) -> Option<PathBuf> {
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    PHOTO_EXTENSIONS
        .iter()
        .map(|ext| dirs.data.join("receipts").join(format!("{hash}.{ext}")))
        .find(|path| path.exists())
}

/// Photos that are stored but not yet in the database, e.g. because the server stopped
/// before it read them.
pub fn unprocessed_photos(dirs: &Dirs) -> Result<Vec<PathBuf>> {
    let conn = open_db(dirs)?;
    let mut unprocessed = Vec::new();
    for path in list_files(&dirs.data.join("receipts"), &PHOTO_EXTENSIONS)? {
        if db::receipt_summary(&conn, &file_name(&path))?.is_none() {
            unprocessed.push(path);
        }
    }
    Ok(unprocessed)
}

/// Opens the database, rebuilding it first if it is from an older version of the program.
pub fn open_db(dirs: &Dirs) -> Result<rusqlite::Connection> {
    std::fs::create_dir_all(&dirs.data)?;
    let path = dirs.data.join(DB_FILE);
    if let Some(conn) = db::open(&path)? {
        return Ok(conn);
    }
    rebuild(dirs, false)?;
    db::open(&path)?.context("The rebuilt database has an unexpected version")
}

fn read_photo(
    path: &Path,
    formats: &[ShopFormat],
    models: &Path,
    ocr: &mut Option<Ocr>,
    reread: bool,
) -> Result<StoredReceipt> {
    let photo = file_name(path);
    let manual = path.with_extension("txt");
    let cache = path.with_extension("ocr.txt");
    if manual.exists() {
        let text = std::fs::read_to_string(&manual)?;
        let parsed = receipt::parse(&text, formats);
        return Ok(StoredReceipt {
            photo,
            text_source: "manual",
            text,
            parsed,
        });
    }
    if cache.exists() && !reread {
        let text = std::fs::read_to_string(&cache)?;
        let parsed = receipt::parse(&text, formats);
        return Ok(StoredReceipt {
            photo,
            text_source: "ocr",
            text,
            parsed,
        });
    }
    let ocr = match ocr {
        Some(ocr) => ocr,
        None => ocr.insert(Ocr::load(models)?),
    };
    let read = receipt::load_photo(path).and_then(|img| receipt::read_receipt(ocr, &img, formats));
    // A broken photo must not stop a rebuild; it shows up as unparsed with the error.
    let (text, parsed) = match read {
        Ok(read) => read,
        Err(e) => (String::new(), Err(e)),
    };
    // Without a matching format the up/down choice may be wrong, so read again next time.
    if parsed.is_ok() {
        std::fs::write(&cache, &text)?;
    }
    Ok(StoredReceipt {
        photo,
        text_source: "ocr",
        text,
        parsed,
    })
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

fn list_files(dir: &Path, extensions: &[&str]) -> Result<Vec<PathBuf>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_lowercase);
        if path.is_file() && ext.is_some_and(|e| extensions.contains(&e.as_str())) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn list_dirs(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(dirs)
}

fn read_toml<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("Reading {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("Parsing {}", path.display()))
}

pub fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(day: u32, party: &str, cents: i64) -> StatementRow {
        StatementRow {
            date: NaiveDate::from_ymd_opt(2026, 11, day).unwrap(),
            party1: party.to_string(),
            party2: party.to_string(),
            description: String::new(),
            cents,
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
    fn rebuilds_from_data_folder() {
        let data = tempfile::tempdir().unwrap();
        let receipts = data.path().join("receipts");
        std::fs::create_dir_all(&receipts).unwrap();
        // A hand-corrected text means the photo itself is never read.
        std::fs::write(receipts.join("abc.jpg"), b"not read").unwrap();
        std::fs::write(
            receipts.join("abc.txt"),
            "ALDI SUD\n191682 Pommes Frites 1kg 1,59 A\n202730 River Zero 0,49 B\nBezahlung DKB Visa Debit\nBetrag 2,08 EUR\n23.11.2026 12:50 T-ID 1\n",
        )
        .unwrap();
        std::fs::write(
            receipts.join("def.txt"),
            "ALDI SUD\n191430 Laugenbrezeln 3,00 A\nSumme 3,00\nBar 5,00\nRückgeld 2,00\n22.11.2026 10:00\n",
        )
        .unwrap();
        std::fs::write(receipts.join("def.jpg"), b"not read").unwrap();
        // A misread second photo of the same cash purchase must not count again.
        std::fs::write(
            receipts.join("ghi.txt"),
            "ALDI SUD\n191430 Laugenbrezeln 8,00 A\nSumme 3,00\nBar 5,00\nRückgeld 2,00\n22.11.2026 10:00\n",
        )
        .unwrap();
        std::fs::write(receipts.join("ghi.jpg"), b"not read").unwrap();
        std::fs::write(
            data.path().join("links.toml"),
            "cash_withdrawal = 'SPARKASSE'\n",
        )
        .unwrap();
        let account = data.path().join("statements/giro");
        std::fs::create_dir_all(&account).unwrap();
        std::fs::write(account.join("account.toml"), "format = \"dkb_new\"\n").unwrap();
        let header = "\"Girokonto\";\"DE00\"\n\"Zeitraum:\";\"\"\n\"Kontostand\";\"\"\n\"\"\n\
            \"Buchungsdatum\";\"Wertstellung\";\"Status\";\"Zahlungspflichtige*r\";\"Zahlungsempfänger*in\";\"Verwendungszweck\";\"Umsatztyp\";\"IBAN\";\"Betrag (€)\"\n";
        let aldi = "\"24.11.26\";\"24.11.26\";\"Gebucht\";\"Me\";\"ALDI SUED\";\"Einkauf\";\"Ausgang\";\"DE1\";\"-2,08\"\n";
        let rent = "\"01.11.26\";\"01.11.26\";\"Gebucht\";\"Me\";\"Landlord\";\"Miete\";\"Ausgang\";\"DE2\";\"-800,00\"\n";
        std::fs::write(account.join("a.csv"), format!("{header}{rent}{aldi}")).unwrap();
        let atm = "\"21.11.26\";\"21.11.26\";\"Gebucht\";\"ISSUER\";\"SPARKASSE MUSTERSTADT\";\"VISA Debitkartenumsatz\";\"Ausgang\";\"DE3\";\"-50\"\n";
        std::fs::write(account.join("b.csv"), format!("{header}{aldi}{atm}")).unwrap();

        let dirs = Dirs {
            data: data.path().to_path_buf(),
            formats: PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../formats")),
            models: PathBuf::from("unused"),
        };
        let count = |conn: &rusqlite::Connection, sql: &str| -> i64 {
            conn.query_row(sql, [], |r| r.get(0)).unwrap()
        };
        for _ in 0..2 {
            rebuild(&dirs, false).unwrap();
            let conn = open_db(&dirs).unwrap();
            assert_eq!(
                count(
                    &conn,
                    "select count(*) from receipt where status = 'ok' and time = '12:50'"
                ),
                1
            );
            assert_eq!(count(&conn, "select count(*) from item"), 4);
            assert_eq!(
                count(&conn, "select count(*) from receipt where retaken = 1"),
                1
            );
            assert_eq!(count(&conn, "select count(*) from statement"), 3);
            assert_eq!(count(&conn, "select sum(cents) from statement"), -85208);
            // The Aldi card payment becomes its two items, the withdrawal becomes the cash
            // receipt's item and the rest; the total stays the same.
            assert_eq!(count(&conn, "select count(*) from link"), 1);
            assert_eq!(count(&conn, "select count(*) from cash_use"), 1);
            assert_eq!(count(&conn, "select count(*) from spending"), 5);
            assert_eq!(count(&conn, "select sum(cents) from spending"), -85208);
            assert_eq!(
                count(
                    &conn,
                    "select cents from spending where name = 'Cash without receipt'"
                ),
                -4700
            );
        }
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

    /// Receipts from the app arrive after the bank lines and must still get linked.
    #[test]
    fn links_a_receipt_that_arrives_later() {
        let data = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            data: data.path().to_path_buf(),
            formats: PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../formats")),
            models: PathBuf::from("unused"),
        };
        create_account(&dirs, "giro", "dkb_new").unwrap();
        let export = "\"Girokonto\";\"DE00\"\n\"\"\n\"\"\n\"\"\n\
            \"Buchungsdatum\";\"Wertstellung\";\"Status\";\"Zahlungspflichtige*r\";\"Zahlungsempfänger*in\";\"Verwendungszweck\";\"Umsatztyp\";\"IBAN\";\"Betrag (€)\"\n\
            \"24.11.26\";\"24.11.26\";\"Gebucht\";\"Me\";\"ALDI SUED\";\"Einkauf\";\"Ausgang\";\"DE1\";\"-2,08\"\n";
        add_statement(&dirs, "giro", export.as_bytes()).unwrap();

        let photo = store_photo(&dirs, b"not read", "jpg").unwrap();
        // A hand-corrected text means the photo itself is never read.
        std::fs::write(
            photo.with_extension("txt"),
            "ALDI SUD\n191682 Pommes Frites 1kg 1,59 A\n202730 River Zero 0,49 B\nBezahlung DKB Visa Debit\nBetrag 2,08 EUR\n23.11.2026 12:50 T-ID 1\n",
        )
        .unwrap();
        process_photo(&dirs, &mut None, &photo).unwrap();
        let links: i64 = open_db(&dirs)
            .unwrap()
            .query_row("select count(*) from link", [], |r| r.get(0))
            .unwrap();
        assert_eq!(links, 1);
    }

    /// A database from an older program version lacks columns; it is rebuilt from the files.
    #[test]
    fn rebuilds_an_old_database() {
        let data = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            data: data.path().to_path_buf(),
            formats: PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../formats")),
            models: PathBuf::from("unused"),
        };
        let old = rusqlite::Connection::open(data.path().join(DB_FILE)).unwrap();
        old.execute_batch("create table receipt (photo text); pragma user_version = 0;")
            .unwrap();
        drop(old);
        let conn = open_db(&dirs).unwrap();
        let texts: i64 = conn
            .query_row("select count(text) from receipt", [], |r| r.get(0))
            .unwrap();
        assert_eq!(texts, 0);
    }
}
