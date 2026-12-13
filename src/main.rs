//! IDM - a fast internet download manager for the command line and the desktop.

mod download;
mod gui;
mod progress;
mod state;
mod util;

use anyhow::{bail, Context, Result};
use clap::Parser;
use download::{Destination, Options};
use progress::ConsoleProgress;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Parser)]
#[command(
    name = "idm",
    version,
    about = "IDM - a fast internet download manager",
    after_help = "Examples:\n  idm https://example.com/big.iso\n  idm https://example.com/big.iso -c 16 -o big.iso\n  idm https://a.com/x.zip https://b.com/y.zip -o downloads\n\nRun idm with no URL to open the window.\nPress Ctrl+C to stop a command line download. Run the same command again to continue."
)]
struct Cli {
    /// One or more URLs to download. With no URL, the window opens.
    #[arg(value_name = "URL")]
    urls: Vec<String>,

    /// Output file (one URL), or output folder (more than one URL)
    #[arg(short, long, value_name = "PATH")]
    output: Option<PathBuf>,

    /// Number of parallel connections for each file
    #[arg(short = 'c', long, default_value_t = download::default_connections())]
    connections: usize,

    /// How many times one connection may retry before it gives up
    #[arg(short = 'r', long, default_value_t = 8)]
    retries: u32,

    /// Seconds to wait for the server to answer
    #[arg(long, default_value_t = 20)]
    timeout: u64,

    /// Extra request header, for example -H "Cookie: a=b". Repeat for more
    #[arg(short = 'H', long = "header", value_name = "NAME: VALUE")]
    headers: Vec<String>,

    /// Ignore saved progress and download from the start
    #[arg(long)]
    no_resume: bool,

    /// Show no progress bar
    #[arg(short, long)]
    quiet: bool,
}

fn parse_headers(raw: &[String]) -> Result<Vec<(String, String)>> {
    let mut headers = Vec::with_capacity(raw.len());
    for item in raw {
        let (name, value) = item
            .split_once(':')
            .with_context(|| format!("header needs the form \"Name: value\": {item}"))?;
        let name = name.trim();
        if name.is_empty() {
            bail!("header name is empty: {item}");
        }
        headers.push((name.to_string(), value.trim().to_string()));
    }
    Ok(headers)
}

fn main() {
    let cli = Cli::parse();

    // No URL: open the desktop window. With a URL the command line works as before.
    if cli.urls.is_empty() {
        if let Err(err) = gui::run() {
            eprintln!("idm: error: {err:#}");
            std::process::exit(1);
        }
        return;
    }

    // The runtime is built only when a download runs, with a few threads and
    // small stacks. The window does not pay for it.
    let runtime = match download::build_runtime() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("idm: error: {err:#}");
            std::process::exit(1);
        }
    };

    if let Err(err) = runtime.block_on(run(cli)) {
        eprintln!("idm: error: {err:#}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<()> {
    if cli.connections == 0 {
        bail!("--connections must be at least 1");
    }

    let opts = Arc::new(Options {
        connections: cli.connections,
        retries: cli.retries,
        connect_timeout: Duration::from_secs(cli.timeout.max(1)),
        headers: parse_headers(&cli.headers)?,
        no_resume: cli.no_resume,
        progress: Arc::new(ConsoleProgress::new(cli.quiet)),
    });

    let client = download::build_client(cli.connections, opts.connect_timeout)?;

    let cancel = Arc::new(AtomicBool::new(false));
    {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                eprintln!("\nidm: stopping, saving progress...");
                cancel.store(true, Ordering::SeqCst);
            }
        });
    }

    let many = cli.urls.len() > 1;
    let mut failed: Vec<String> = Vec::new();

    for url in &cli.urls {
        if cancel.load(Ordering::SeqCst) {
            break;
        }

        let dest = match &cli.output {
            Some(path) if !many && !path.is_dir() => Destination::Exact(path.clone()),
            Some(path) => Destination::InDir(path.clone()),
            None => Destination::InDir(std::env::current_dir()?),
        };

        match download::download(&client, url, dest, &opts, cancel.clone()).await {
            Ok(path) => {
                if !cli.quiet {
                    println!("idm: saved {}", path.display());
                }
            }
            Err(err) => {
                if cancel.load(Ordering::SeqCst) {
                    eprintln!("idm: {err:#}");
                    break;
                }
                eprintln!("idm: {url}: {err:#}");
                failed.push(url.clone());
            }
        }
    }

    if cancel.load(Ordering::SeqCst) {
        return Ok(());
    }
    if !failed.is_empty() {
        bail!("{} of {} download(s) failed", failed.len(), cli.urls.len());
    }
    Ok(())
}
