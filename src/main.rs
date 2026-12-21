use anyhow::{bail, Result};
use clap::Parser;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use mydownloader::crawler::{crawl, Config};
use mydownloader::download::file_name_from_url;
use mydownloader::events::{Reporter, Update};
use mydownloader::filters::{parse_size, Filters};
use mydownloader::http::{Client, Engine};
use mydownloader::manifest::{self, is_sha256_hex};
use mydownloader::polite::RetryPolicy;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use url::Url;

/// MyDownloader - downloads files over HTTP, with resume after interruption.
#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// URL to download (a file, or a web page whose linked files are downloaded too)
    #[arg(required_unless_present = "verify")]
    url: Option<Url>,

    /// Directory where files are saved
    #[arg(short, long, default_value = "downloads")]
    out: PathBuf,

    /// How many link levels to follow (0 = only the given URL)
    #[arg(short, long, default_value_t = 1)]
    depth: u32,

    /// Maximum number of simultaneous downloads
    #[arg(short, long, default_value_t = 4)]
    jobs: usize,

    /// Also follow links found on pages of other hosts
    #[arg(long)]
    any_host: bool,

    /// Ignore saved crawl state and start over
    #[arg(long)]
    fresh: bool,

    /// How many times to retry a download that fails with a temporary error
    /// (5xx, 429, dropped connection)
    #[arg(long, default_value_t = 3)]
    retries: u32,

    /// Minimum pause between two requests to the same host, in milliseconds
    #[arg(long, default_value_t = 0)]
    delay_ms: u64,

    /// Do not read robots.txt (only for sites you own or may crawl freely)
    #[arg(long)]
    ignore_robots: bool,

    /// Only follow and download URLs matching this regular expression (repeatable)
    #[arg(long)]
    include: Vec<String>,

    /// Skip URLs matching this regular expression (repeatable)
    #[arg(long)]
    exclude: Vec<String>,

    /// Skip files larger than this, for example 500K, 20M or 1G
    #[arg(long, value_parser = parse_size)]
    max_size: Option<u64>,

    /// Connections per file: with 2 or more, big files are fetched in parallel segments
    #[arg(short, long, default_value_t = 1)]
    connections: usize,

    /// Limit the total download speed, in bytes per second, for example 500K or 2M
    #[arg(long, value_parser = parse_size)]
    limit_rate: Option<u64>,

    /// Update an earlier download: ask the server about each file and fetch only what changed
    #[arg(long)]
    sync: bool,

    /// The SHA-256 the file at the given URL must have (64 hex digits). A file that does not
    /// match is deleted. Meant for a single file (`-d 0`); with deeper crawls it applies to the
    /// first URL only.
    #[arg(long, value_name = "HEX", value_parser = parse_sha256)]
    sha256: Option<String>,

    /// A list of SHA-256 sums in the format of `sha256sum` (a `SHA256SUMS` file, or its URL).
    /// Every downloaded file named in it is checked, and deleted if it does not match.
    #[arg(long, value_name = "FILE_OR_URL")]
    checksums: Option<String>,

    /// When done, make the links in the saved pages point at the saved files (offline browsing)
    #[arg(long)]
    rewrite_links: bool,

    /// Check the files in the output directory against their recorded SHA-256, then exit
    #[arg(long, conflicts_with_all = ["url", "sync", "sha256", "checksums", "rewrite_links"])]
    verify: bool,

    /// HTTP client to use: `reqwest` (the library) or `native` (our own HTTP/1.1 client)
    #[arg(long, value_parser = clap::value_parser!(Engine), default_value_t = Engine::Reqwest)]
    engine: Engine,
}

/// Shows engine updates as progress bars plus one `saved ...` line per finished file.
struct CliReporter {
    multi: MultiProgress,
    bars: Mutex<HashMap<Url, ProgressBar>>,
}

impl CliReporter {
    fn new() -> Self {
        CliReporter {
            multi: MultiProgress::new(),
            bars: Mutex::new(HashMap::new()),
        }
    }

    fn style() -> ProgressStyle {
        ProgressStyle::with_template("{msg} [{bar:40}] {bytes}/{total_bytes} ({bytes_per_sec})")
            .expect("valid template")
            .progress_chars("=> ")
    }

    fn remove_bar(&self, url: &Url) {
        if let Some(bar) = self.bars.lock().unwrap().remove(url) {
            bar.finish_and_clear();
        }
    }
}

impl Reporter for CliReporter {
    fn report(&self, update: Update) {
        match update {
            Update::Resuming { done, pending } => {
                self.multi.suspend(|| {
                    println!("resuming previous crawl: {done} already done, {pending} to go")
                });
            }
            Update::Started { url } => {
                let bar = self.multi.add(ProgressBar::new_spinner());
                bar.set_style(Self::style());
                bar.set_message(file_name_from_url(&url));
                self.bars.lock().unwrap().insert(url, bar);
            }
            Update::Progress {
                url,
                downloaded,
                total,
            } => {
                if let Some(bar) = self.bars.lock().unwrap().get(&url) {
                    if let Some(total) = total {
                        bar.set_length(total);
                    }
                    bar.set_position(downloaded);
                }
            }
            Update::Saved { url, path } => {
                self.remove_bar(&url);
                self.multi.suspend(|| println!("saved {}", path.display()));
            }
            Update::Failed { url, error } => {
                self.remove_bar(&url);
                self.multi.suspend(|| eprintln!("failed {url}: {error}"));
            }
            Update::Retrying {
                url,
                attempt,
                max_attempts,
                delay,
                reason,
            } => {
                self.multi.suspend(|| {
                    eprintln!(
                        "retrying {url} in {delay:.1?} (attempt {attempt}/{max_attempts}): {reason}"
                    )
                });
            }
            Update::Excluded { url, reason } => {
                self.remove_bar(&url);
                self.multi.suspend(|| println!("skipped {url}: {reason}"));
            }
            Update::Unchanged { url } => {
                self.remove_bar(&url);
                self.multi.suspend(|| println!("unchanged {url}"));
            }
            Update::Notice { text } => {
                self.multi.suspend(|| eprintln!("note: {text}"));
            }
        }
    }
}

fn parse_sha256(text: &str) -> Result<String, String> {
    if is_sha256_hex(text.trim()) {
        Ok(text.trim().to_ascii_lowercase())
    } else {
        Err("a SHA-256 is 64 hexadecimal digits".to_string())
    }
}

/// `--verify`: checks the saved files and returns the exit code.
fn verify_command(out: &std::path::Path) -> Result<i32> {
    let report = manifest::verify(out)?;
    if report.checked == 0 {
        println!("Nothing to check: no recorded files in {}", out.display());
        return Ok(0);
    }
    for path in &report.changed {
        println!("CHANGED  {path}");
    }
    for path in &report.missing {
        println!("MISSING  {path}");
    }
    println!(
        "{} files checked: {} ok, {} changed, {} missing",
        report.checked,
        report.ok,
        report.changed.len(),
        report.missing.len()
    );
    Ok(if report.is_clean() { 0 } else { 1 })
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    if args.verify {
        std::process::exit(verify_command(&args.out)?);
    }

    let client = Client::new(
        args.engine,
        concat!("MyDownloader/", env!("CARGO_PKG_VERSION")),
        Duration::from_secs(15),
    )?;

    let checksums = match &args.checksums {
        Some(source) => {
            let list = mydownloader::checksums::load(source, &client).await?;
            eprintln!("note: {} checksums loaded from {source}", list.len());
            list
        }
        None => Default::default(),
    };
    if let Some(note) = client.proxy_notice() {
        eprintln!("note: {note}");
    }
    let filters = Filters::new(&args.include, &args.exclude, args.max_size)?;
    let cfg = Config {
        max_depth: args.depth,
        out: args.out,
        jobs: args.jobs,
        any_host: args.any_host,
        fresh: args.fresh,
        retry: RetryPolicy {
            max_attempts: args.retries.saturating_add(1),
            ..RetryPolicy::default()
        },
        delay: Duration::from_millis(args.delay_ms),
        respect_robots: !args.ignore_robots,
        filters,
        connections: args.connections.max(1),
        rate_limit: args.limit_rate,
        sync: args.sync,
        expect_sha256: args.sha256,
        checksums,
        rewrite_links: args.rewrite_links,
    };
    let reporter = CliReporter::new();

    let Some(url) = args.url else {
        unreachable!("clap requires a URL unless --verify is given");
    };
    let summary = crawl(&client, url, &cfg, &reporter).await?;
    println!(
        "{} downloaded, {} failed, {} skipped (finished in an earlier run), {} excluded, {} unchanged",
        summary.downloaded, summary.failed, summary.skipped, summary.excluded, summary.unchanged
    );
    if summary.interrupted {
        println!("Interrupted. Run the same command again to resume.");
        std::process::exit(130);
    }
    if summary.failed > 0 {
        bail!("{} download(s) failed", summary.failed);
    }
    Ok(())
}
