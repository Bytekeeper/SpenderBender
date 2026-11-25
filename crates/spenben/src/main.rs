//! Command line: turns arguments into calls to spenben-core and prints the results.

use anyhow::Result;
use chrono::NaiveDate;
use clap::Parser;
use spenben_core::report::{self, Aggregate, Filter, GroupConfig};
use spenben_core::{data, export, import, Dirs};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use tokio::runtime::Runtime;
use warp::Filter as _;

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
        #[command(flatten)]
        dirs: DirArgs,
    },
    /// Show a QR code that sets up the phone app. Needs the token in SPENBEN_TOKEN.
    Pair {
        /// How the phone reaches the server, e.g. https://192.168.1.10:8080
        #[arg(long)]
        url: String,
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
    /// Group mapping file, with [parties] and [items]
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
    #[arg(short = 's', long)]
    graph: bool,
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
    #[arg(short = 's', long)]
    graph: bool,
    #[arg(short, long)]
    output: Option<PathBuf>,
}

fn main() -> Result<()> {
    match Command::parse() {
        Command::Report(args) => {
            let format = import::load_format(&args.file_format)?;
            let groups = load_groups(args.groups.as_deref())?;
            let result = report::statement_file(&args.file, &format, groups)?;
            write_report(result, args.graph, args.output)
        }
        Command::Spending(args) => {
            let groups = load_groups(args.groups.as_deref())?;
            let filter = Filter {
                from: args.from,
                to: args.to,
                accounts: args.account,
            };
            let conn = data::open_db(&args.dirs.into())?;
            let result = report::spending(&conn, groups, &filter)?;
            write_report(result, args.graph, args.output)
        }
        Command::Rebuild { dirs, reread } => {
            print_rebuilt(&data::rebuild(&dirs.into(), reread)?);
            Ok(())
        }
        Command::AddReceipt { photo, dirs } => {
            let dirs = dirs.into();
            let bytes = std::fs::read(&photo)?;
            let extension = photo.extension().and_then(|e| e.to_str()).unwrap_or("");
            let path = data::store_photo(&dirs, &bytes, extension)?;
            let stored = data::process_photo(&dirs, &mut None, &path)?;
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
        Command::Serve { listen, dirs } => spenben_server::serve(dirs.into(), listen),
        Command::Pair { url, dirs } => spenben_server::pair(&dirs.into(), &url),
    }
}

fn load_groups(path: Option<&Path>) -> Result<GroupConfig> {
    path.map_or_else(|| Ok(GroupConfig::default()), report::load_groups)
}

fn print_rebuilt(rebuilt: &data::Rebuilt) {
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

fn write_report(result: Aggregate, graph: bool, output: Option<PathBuf>) -> Result<()> {
    for party in &result.parties_without_group {
        eprintln!("No group mapping found for '{party}'");
    }
    if !result.items_without_group.is_empty() {
        eprintln!("Receipt items without a group in [items], counted in their shop's group:");
        for name in &result.items_without_group {
            eprintln!("  {name}");
        }
    }
    if graph {
        return show_graph(result);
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

fn show_graph(result: Aggregate) -> Result<()> {
    let rt = Runtime::new()?;
    let mut rng = oorandom::Rand64::new(std::time::UNIX_EPOCH.elapsed()?.as_nanos());
    let prefix = rng.rand_u64().to_string();
    println!("Hosting web server on http://127.0.0.1:3030/{}/", prefix);
    rt.block_on(async {
        let data = serde_json::to_string(&result)?;
        let data = warp::path!("data.json").map(move || data.clone());
        let html = warp::path::end().map(|| warp::reply::html(include_str!("../res/index.html")));
        let content = warp::path(prefix).and(html.or(data));
        let pure_css = warp::path!("pure-min.css").map(|| include_str!("../res/pure-min.css"));
        let chart_js = warp::path!("chart.js").map(|| include_str!("../res/chart.js"));
        warp::serve(content.or(pure_css).or(chart_js))
            .run(([127, 0, 0, 1], 3030))
            .await;
        Ok::<(), anyhow::Error>(())
    })
}
