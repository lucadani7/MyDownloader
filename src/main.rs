use anyhow::{bail, Result};
use clap::Parser;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use mydownloader::crawler::{crawl, Config};
use mydownloader::download::file_name_from_url;
use mydownloader::events::{Reporter, Update};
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
    url: Url,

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
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    let client = reqwest::Client::builder()
        .user_agent(concat!("MyDownloader/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .build()?;

    let cfg = Config {
        max_depth: args.depth,
        out: args.out,
        jobs: args.jobs,
        any_host: args.any_host,
        fresh: args.fresh,
    };
    let reporter = CliReporter::new();

    let summary = crawl(&client, args.url, &cfg, &reporter).await?;
    println!(
        "{} downloaded, {} failed, {} skipped (finished in an earlier run)",
        summary.downloaded, summary.failed, summary.skipped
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
