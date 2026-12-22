//! Command line: turns arguments into calls to spenben-core and prints the results.

use anyhow::{bail, Result};
use chrono::NaiveDate;
use clap::Parser;
use qrcode::render::unicode::Dense1x2;
use spenben_core::report::{self, Aggregate, Filter, GroupConfig};
use spenben_core::{export, import, Dirs};
use spenben_core::{receipts, store};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[derive(Parser)]
enum Command {
    /// Summarize one bank CSV file
    Report(ReportArgs),
    /// Recreate the database from the data folder
    Rebuild {
        #[command(flatten)]
        dirs: DirArgs,
        /// Run OCR again instead of using cached OCR text, e.g. after a model update
        #[arg(long)]
        reread: bool,
    },
    /// Summarize spending from the database, with receipt items in place of bank lines
    Spending(SpendingArgs),
    /// Add a receipt photo to the data folder and the database
    AddReceipt {
        photo: PathBuf,
        #[command(flatten)]
        dirs: DirArgs,
    },
    /// Receive receipt photos from the phone app over HTTPS. Needs the token in SPENBEN_TOKEN.
    Serve {
        /// Address to listen on
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: SocketAddr,
        /// Plain HTTP without encryption, for a web server with HTTPS in front, such as Caddy
        #[arg(long, env = "SPENBEN_HTTP")]
        http: bool,
        #[command(flatten)]
        dirs: DirArgs,
    },
    /// Show a QR code that sets up the phone app. Needs the token in SPENBEN_TOKEN.
    Pair {
        /// How the phone reaches the server, e.g. https://192.168.1.10:8080
        #[arg(long)]
        url: String,
        /// The URL leads to a web server with a certificate from an authority, such as Caddy
        #[arg(long)]
        public_certificate: bool,
        #[command(flatten)]
        dirs: DirArgs,
    },
}

#[derive(clap::Args)]
struct DirArgs {
    /// Data folder with receipts/, statements/ and the database
    #[arg(long, default_value = "data")]
    data: PathBuf,
    /// Folder with the bank formats and receipts/ shop formats
    #[arg(long, default_value = "formats")]
    formats: PathBuf,
    /// Folder with the OCR model files
    #[arg(long, default_value = "models")]
    models: PathBuf,
}

impl From<DirArgs> for Dirs {
    fn from(args: DirArgs) -> Self {
        Dirs {
            data: args.data,
            formats: args.formats,
            models: args.models,
        }
    }
}

#[derive(clap::Args)]
struct SpendingArgs {
    #[command(flatten)]
    dirs: DirArgs,
    /// Group mapping file, with [parties] and [items]; default is the sorting done in the browser
    #[arg(short, long)]
    groups: Option<PathBuf>,
    /// Only these accounts (repeatable); cash receipts are in the account "cash"
    #[arg(short, long)]
    account: Vec<String>,
    /// First day, YYYY-MM-DD
    #[arg(long)]
    from: Option<NaiveDate>,
    /// Last day, YYYY-MM-DD
    #[arg(long)]
    to: Option<NaiveDate>,
    #[arg(short, long)]
    output: Option<PathBuf>,
}

#[derive(clap::Args)]
struct ReportArgs {
    /// CSV File to import
    file: PathBuf,
    /// Group mapping file
    #[arg(short, long)]
    groups: Option<PathBuf>,
    /// Input CSV specification
    #[arg(short = 'i', long, alias = "ff")]
    file_format: PathBuf,
    #[arg(short, long)]
    output: Option<PathBuf>,
}

fn main() -> Result<()> {
    match Command::parse() {
        Command::Report(args) => {
            let format = import::load_format(&args.file_format)?;
            let groups = load_groups(args.groups.as_deref())?;
            let result = report::statement_file(&args.file, &format, groups)?;
            write_report(result, args.output)
        }
        Command::Spending(args) => {
            let groups = args
                .groups
                .as_deref()
                .map(report::load_groups)
                .transpose()?;
            let filter = Filter {
                from: args.from,
                to: args.to,
                accounts: args.account,
            };
            let Some(result) = report::spending(&args.dirs.into(), groups, &filter)? else {
                bail!(
                    "No spending in the database for these options; run `spenben rebuild` first?"
                );
            };
            write_report(result, args.output)
        }
        Command::Rebuild { dirs, reread } => {
            print_rebuilt(&store::rebuild(&dirs.into(), reread)?);
            Ok(())
        }
        Command::AddReceipt { photo, dirs } => {
            let dirs = dirs.into();
            let bytes = std::fs::read(&photo)?;
            let extension = photo.extension().and_then(|e| e.to_str()).unwrap_or("");
            let path = receipts::store_photo(&dirs, &bytes, extension)?;
            let stored = receipts::process_photo(&dirs, &mut None, &path)?;
            match &stored.parsed {
                Ok(r) if r.is_balanced() => println!(
                    "{}: {} items, {} {:?}",
                    stored.photo,
                    r.items.len(),
                    r.shop,
                    r.date
                ),
                Ok(r) => println!(
                    "{}: items don't add up to the total ({} {:?})",
                    stored.photo, r.shop, r.date
                ),
                Err(e) => println!("{}: {e}", stored.photo),
            }
            Ok(())
        }
        Command::Serve { listen, http, dirs } => spenben_server::serve(dirs.into(), listen, http),
        Command::Pair {
            url,
            public_certificate,
            dirs,
        } => {
            let code = spenben_server::pairing_code(&dirs.into(), &url, public_certificate)?;
            let qr = qrcode::QrCode::new(code)
                .map_err(|e| anyhow::anyhow!("QR code: {e}"))?
                .render::<Dense1x2>()
                // Inverted, because terminals mostly show light text on dark.
                .dark_color(Dense1x2::Light)
                .light_color(Dense1x2::Dark)
                .build();
            println!("{qr}");
            println!(
                "In the app: Server > Scan QR code. The code holds the token, so don't share it."
            );
            Ok(())
        }
    }
}

fn load_groups(path: Option<&Path>) -> Result<GroupConfig> {
    path.map_or_else(|| Ok(GroupConfig::default()), report::load_groups)
}

fn print_rebuilt(rebuilt: &store::Rebuilt) {
    let links = &rebuilt.links;
    println!(
        "Receipts: {:?}, statement lines: {}",
        rebuilt.receipts, rebuilt.statement_lines
    );
    println!(
        "Receipts linked to bank lines: {} automatically, {} by links.toml",
        links.automatic, links.manual
    );
    println!("Cash withdrawals: {}", links.cash_withdrawals);
    if links.uncovered_cash_cents != 0 {
        println!(
            "Cash receipts no withdrawal paid for: {:.2}",
            links.uncovered_cash_cents as f64 / 100.0
        );
    }
    for problem in &links.unmatched_overrides {
        eprintln!("links.toml: {problem}");
    }
    if !links.missing.is_empty() {
        println!("Card receipts without a bank line (fix in links.toml):");
        for r in &links.missing {
            let id = &r.photo[..r.photo.len().min(12)];
            println!(
                "  {id} {} {} {:.2}",
                r.date,
                r.shop,
                r.total_cents as f64 / 100.0
            );
        }
    }
}

fn write_report(result: Aggregate, output: Option<PathBuf>) -> Result<()> {
    for party in &result.parties_without_group {
        eprintln!("No group mapping found for '{party}'");
    }
    if !result.items_without_group.is_empty() {
        eprintln!("Receipt items without a group in [items], counted in their shop's group:");
        for name in &result.items_without_group {
            eprintln!("  {name}");
        }
    }
    println!(
        "Summary of spending and revenue from {} to {} ({} days)",
        result.start,
        result.end,
        result.days()
    );
    for (group, amount) in &result.stats_summary {
        println!(
            "{:10.2} ({:10.2} / month) {}",
            amount,
            result.per_month(*amount),
            group
        );
    }
    for (month, groups) in &result.stats_monthly {
        println!("{month}");
        let spending = groups.iter().filter(|(_, a)| *a < 0.0);
        for (group, amount) in spending.chain(groups.iter().filter(|(_, a)| *a >= 0.0)) {
            println!("{:10.2} {}", amount, group);
        }
        println!();
    }
    std::fs::write(
        output.unwrap_or("result.xlsx".into()),
        export::xlsx(&result)?,
    )?;
    Ok(())
}
