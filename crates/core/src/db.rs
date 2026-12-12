//! The SQLite database is a cache: `rebuild` recreates it from the data folder at any time.

use crate::receipts::{Status, StoredReceipt};
use crate::statements::StatementRow;
use anyhow::Result;
use receipt::Payment;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::path::Path;

const SCHEMA: &str = "
create table if not exists receipt (
    id integer primary key,
    photo text not null unique,         -- file name in receipts/
    status text not null,               -- ok | unbalanced | unparsed
    text_source text not null,          -- ocr | manual
    shop text,
    date text,                          -- YYYY-MM-DD
    time text,                          -- HH:MM
    payment text,                       -- card | cash | unknown
    total_cents integer,
    items_cents integer,
    error text,
    retaken integer not null default 0, -- 1 if another photo of the same purchase is used
    text text not null default ''       -- the text that was parsed
);
create table if not exists item (
    receipt_id integer not null references receipt(id) on delete cascade,
    position integer not null,
    article text,
    name text not null,
    cents integer not null,
    primary key (receipt_id, position)
);
create table if not exists statement (
    id integer primary key,
    account text not null,
    source text not null,               -- CSV file name in statements/<account>/
    date text not null,
    party1 text not null,
    party2 text not null,
    description text not null,
    cents integer not null,
    iban text not null,                 -- the other side's account, or empty
    cash integer not null default 0     -- 1 for a cash withdrawal
);
create table if not exists own_iban (
    iban text primary key,
    account text not null
);
create table if not exists link (
    receipt_id integer primary key references receipt(id) on delete cascade,
    statement_id integer not null unique references statement(id) on delete cascade,
    manual integer not null             -- 1 if set in links.toml
);
-- How much of a cash withdrawal paid for a cash receipt.
create table if not exists cash_use (
    statement_id integer not null references statement(id) on delete cascade,
    receipt_id integer not null references receipt(id) on delete cascade,
    cents integer not null,
    primary key (statement_id, receipt_id)
);
-- The bank lines, with receipts in place of the lines they explain, so nothing counts twice:
-- a card payment with a readable receipt becomes its items, and a cash withdrawal becomes
-- the cash receipts it paid plus the rest, spent without a receipt or still in the wallet.
-- Receipts whose items don't add up count with their bank line or total instead, which still
-- names the receipt. transfer_to is the other account of a transfer between own accounts,
-- bank_text the description of the bank line also where name is an item.
create view if not exists spending as
with card_linked as (
    select l.statement_id, r.id as receipt_id, r.status
    from link l join receipt r on r.id = l.receipt_id
)
select s.date, s.account, s.party1, s.party2, s.description as name, s.cents, c.receipt_id,
       (select o.account from own_iban o where o.iban = s.iban and o.account != s.account)
           as transfer_to,
       s.description as bank_text
from statement s left join card_linked c on c.statement_id = s.id
where s.cash = 0 and (c.status is null or c.status != 'ok')
union all
select s.date, s.account, s.party1, s.party2, i.name, -i.cents, c.receipt_id, null, s.description
from card_linked c
join statement s on s.id = c.statement_id
join item i on i.receipt_id = c.receipt_id
where c.status = 'ok'
union all
select * from (
    select s.date, s.account, s.party1, s.party2, 'Cash without receipt' as name,
           s.cents + coalesce(sum(u.cents), 0) as cents, null as receipt_id, null,
           s.description
    from statement s left join cash_use u on u.statement_id = s.id
    where s.cash = 1
    group by s.id
) where cents != 0
union all
select r.date, 'cash', '', r.shop, i.name, -i.cents, r.id, null, ''
from receipt r join item i on i.receipt_id = r.id
where r.payment = 'cash' and r.status = 'ok' and r.retaken = 0
union all
select r.date, 'cash', '', r.shop, r.shop, -r.total_cents, r.id, null, ''
from receipt r
where r.payment = 'cash' and r.status = 'unbalanced' and r.retaken = 0;
";

/// Raise it with every change to SCHEMA; older databases are then rebuilt from the data folder.
const SCHEMA_VERSION: i64 = 4;

/// Opens the database, or `None` if it was made for another SCHEMA and must be rebuilt.
pub fn open(path: &Path) -> Result<Option<Connection>> {
    let fresh = !path.exists();
    let conn = open_any_version(path)?;
    let version: i64 = conn.query_row("pragma user_version", [], |r| r.get(0))?;
    if fresh {
        recreate(&conn)?;
    } else if version != SCHEMA_VERSION {
        return Ok(None);
    }
    Ok(Some(conn))
}

/// Opens the database without looking at its version, to rebuild it.
pub fn open_any_version(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    // With a write-ahead log, pages can be read while another request writes.
    conn.execute_batch("pragma journal_mode = wal; pragma foreign_keys = on;")?;
    Ok(conn)
}

/// Replaces all tables with empty ones of the current SCHEMA. Inside a transaction, readers
/// keep seeing the old content until the new one is committed.
pub fn recreate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "drop view if exists spending;
         drop table if exists cash_use;
         drop table if exists link;
         drop table if exists item;
         drop table if exists statement;
         drop table if exists own_iban;
         drop table if exists receipt;",
    )?;
    conn.execute_batch(SCHEMA)?;
    conn.execute_batch(&format!("pragma user_version = {SCHEMA_VERSION};"))?;
    Ok(())
}

/// A photo that didn't read well gets retaken, so several photos can show one purchase
/// (same shop, date, time and total). Only one of them counts: a balanced one if there is one.
fn mark_retakes(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "update receipt set retaken = 0;
         update receipt set retaken = 1
         where status != 'unparsed' and exists (
             select 1 from receipt b
             where b.id != receipt.id and b.status != 'unparsed'
               and b.shop = receipt.shop and b.date = receipt.date
               and b.time is receipt.time and b.total_cents = receipt.total_cents
               and (b.status = 'ok' and receipt.status = 'unbalanced'
                    or b.status = receipt.status and b.id > receipt.id));",
    )?;
    Ok(())
}

/// Replaces an earlier reading of the same photo.
pub fn put_receipt(conn: &Connection, stored: &StoredReceipt) -> Result<()> {
    conn.execute("delete from receipt where photo = ?1", [&stored.photo])?;
    let receipt = match &stored.parsed {
        Ok(receipt) => receipt,
        Err(e) => {
            conn.execute(
                "insert into receipt (photo, status, text_source, error, text) values (?1, 'unparsed', ?2, ?3, ?4)",
                params![stored.photo, stored.text_source, e.to_string(), stored.text],
            )?;
            return Ok(());
        }
    };
    let status = Status::of(&stored.parsed).as_str();
    let payment = match receipt.payment {
        Payment::Card => "card",
        Payment::Cash => "cash",
        Payment::Unknown => "unknown",
    };
    conn.execute(
        "insert into receipt (photo, status, text_source, shop, date, time, payment, total_cents, items_cents, text)
         values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            stored.photo,
            status,
            stored.text_source,
            receipt.shop,
            receipt.date.map(|d| d.to_string()),
            receipt.time.map(|t| t.format("%H:%M").to_string()),
            payment,
            receipt.total_cents,
            receipt.items_cents(),
            stored.text,
        ],
    )?;
    let receipt_id = conn.last_insert_rowid();
    for (position, item) in receipt.items.iter().enumerate() {
        conn.execute(
            "insert into item (receipt_id, position, article, name, cents) values (?1, ?2, ?3, ?4, ?5)",
            params![receipt_id, position as i64, item.article, item.name, item.cents],
        )?;
    }
    mark_retakes(conn)
}

pub fn insert_own_iban(conn: &Connection, account: &str, iban: &str) -> Result<()> {
    conn.execute(
        "insert or ignore into own_iban (iban, account) values (?1, ?2)",
        [iban, account],
    )?;
    Ok(())
}

pub fn insert_statement(
    conn: &Connection,
    account: &str,
    source: &str,
    row: &StatementRow,
) -> Result<()> {
    conn.execute(
        "insert into statement (account, source, date, party1, party2, description, cents, iban)
         values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            account,
            source,
            row.date.to_string(),
            row.party1,
            row.party2,
            row.description,
            row.cents,
            row.iban
        ],
    )?;
    Ok(())
}

#[derive(Serialize)]
pub struct ReceiptSummary {
    pub status: String,
    pub shop: Option<String>,
    pub date: Option<String>,
    pub time: Option<String>,
    pub total_cents: Option<i64>,
    pub items: i64,
    pub error: Option<String>,
}

pub fn receipt_summary(conn: &Connection, photo: &str) -> Result<Option<ReceiptSummary>> {
    let summary = conn
        .query_row(
            "select status, shop, date, time, total_cents,
                    (select count(*) from item where receipt_id = receipt.id), error
             from receipt where photo = ?1",
            [photo],
            |r| {
                Ok(ReceiptSummary {
                    status: r.get(0)?,
                    shop: r.get(1)?,
                    date: r.get(2)?,
                    time: r.get(3)?,
                    total_cents: r.get(4)?,
                    items: r.get(5)?,
                    error: r.get(6)?,
                })
            },
        )
        .optional()?;
    Ok(summary)
}
