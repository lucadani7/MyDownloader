//! MyDownloader desktop app (egui). Run with:
//!     cargo run --features gui --bin mydownloader-gui
//!
//! The crawl runs on a background thread with its own tokio runtime and talks to the UI
//! through a channel. "Pause" cancels the crawl; "Start" on the same URL resumes it from
//! the journal, so closing the window mid-download is safe too.

mod icon;

use eframe::egui;
use mydownloader::crawler::{crawl_with_cancel, Config, Summary};
use mydownloader::download::file_name_from_url;
use mydownloader::events::{Reporter, Update};
use mydownloader::filters::{parse_size, Filters};
use mydownloader::http::{Client, Engine};
use mydownloader::manifest::{self, is_sha256_hex};
use mydownloader::polite::RetryPolicy;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use url::Url;

const MAX_LOG_LINES: usize = 1000;

/// Messages from the background thread to the UI.
enum Msg {
    Update(Update),
    Finished(Result<Summary, String>),
    /// The result of "Check saved files".
    Checked(String),
}

/// Forwards engine updates to the UI thread and wakes it up to redraw.
struct ChannelReporter {
    tx: Sender<Msg>,
    ctx: egui::Context,
}

impl Reporter for ChannelReporter {
    fn report(&self, update: Update) {
        let _ = self.tx.send(Msg::Update(update));
        self.ctx.request_repaint();
    }
}

#[derive(PartialEq, Clone, Copy)]
enum RunState {
    Idle,
    Running,
    Pausing,
}

struct Active {
    url: Url,
    name: String,
    downloaded: u64,
    total: Option<u64>,
}

struct App {
    // inputs
    url: String,
    out: String,
    depth: u32,
    jobs: usize,
    any_host: bool,
    fresh: bool,
    retries: u32,
    delay_ms: u64,
    respect_robots: bool,
    /// One regular expression per line.
    include: String,
    exclude: String,
    /// For example `20M`; empty means no limit.
    max_size: String,
    connections: usize,
    /// Bytes per second, for example `2M`; empty means no limit.
    limit_rate: String,
    /// Use our own HTTP/1.1 client instead of reqwest.
    native_engine: bool,
    /// Only fetch what changed since the last download.
    sync: bool,
    /// Make the saved pages browsable offline when the crawl is done.
    rewrite_links: bool,
    /// The SHA-256 the first file must have. Not saved: it belongs to one download.
    sha256: String,
    /// A list of expected SHA-256 sums (`SHA256SUMS`): a file or a URL. Not saved either.
    checksums: String,
    // run state
    state: RunState,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    stop: Option<Arc<Notify>>,
    // what to show
    active: Vec<Active>,
    log: Vec<String>,
    saved: usize,
    failed: usize,
    skipped: usize,
    status: String,
    /// Settings as last written to disk.
    saved_settings: Settings,
}

fn default_out_dir() -> String {
    match std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        Ok(home) => PathBuf::from(home)
            .join("Downloads")
            .join("MyDownloader")
            .display()
            .to_string(),
        Err(_) => "downloads".to_string(),
    }
}

/// What the app remembers between launches.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    url: String,
    out: String,
    depth: u32,
    jobs: usize,
    any_host: bool,
    retries: u32,
    delay_ms: u64,
    respect_robots: bool,
    include: String,
    exclude: String,
    max_size: String,
    connections: usize,
    limit_rate: String,
    native_engine: bool,
    sync: bool,
    rewrite_links: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            url: String::new(),
            out: default_out_dir(),
            depth: 1,
            jobs: 4,
            any_host: false,
            retries: 3,
            delay_ms: 0,
            respect_robots: true,
            include: String::new(),
            exclude: String::new(),
            max_size: String::new(),
            connections: 1,
            limit_rate: String::new(),
            native_engine: false,
            sync: false,
            rewrite_links: false,
        }
    }
}

/// `<config dir>/MyDownloader/settings.json`, with the config dir of the current OS.
fn settings_path() -> Option<PathBuf> {
    let base = if cfg!(target_os = "macos") {
        PathBuf::from(std::env::var_os("HOME")?).join("Library/Application Support")
    } else if cfg!(target_os = "windows") {
        PathBuf::from(std::env::var_os("APPDATA")?)
    } else {
        match std::env::var_os("XDG_CONFIG_HOME") {
            Some(dir) => PathBuf::from(dir),
            None => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
        }
    };
    Some(base.join("MyDownloader").join("settings.json"))
}

fn load_settings() -> Settings {
    let loaded = settings_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<Settings>(&text).ok());
    let mut settings = loaded.unwrap_or_default();
    // keep whatever was in the file within what the UI allows
    settings.depth = settings.depth.min(10);
    settings.jobs = settings.jobs.clamp(1, 16);
    settings.retries = settings.retries.min(10);
    settings.connections = settings.connections.clamp(1, 8);
    settings.delay_ms = settings.delay_ms.min(60_000);
    if settings.out.trim().is_empty() {
        settings.out = default_out_dir();
    }
    settings
}

/// Best effort: a settings file that cannot be written must not get in the user's way.
fn save_settings(settings: &Settings) {
    let Some(path) = settings_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(settings) {
        let _ = std::fs::write(path, text);
    }
}

/// The non-empty lines of a text box, trimmed: one pattern each.
fn pattern_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

async fn run_crawl(
    url: Url,
    mut cfg: Config,
    checksums_source: String,
    engine: Engine,
    reporter: ChannelReporter,
    stop: Arc<Notify>,
) -> Result<Summary, String> {
    let client = Client::new(
        engine,
        concat!("MyDownloader/", env!("CARGO_PKG_VERSION")),
        Duration::from_secs(15),
    )
    .map_err(|e| e.to_string())?;
    if let Some(text) = client.proxy_notice() {
        reporter.report(Update::Notice { text });
    }
    if !checksums_source.is_empty() {
        cfg.checksums = mydownloader::checksums::load(&checksums_source, &client)
            .await
            .map_err(|e| format!("{e:#}"))?;
        reporter.report(Update::Notice {
            text: format!(
                "{} checksums loaded from {checksums_source}",
                cfg.checksums.len()
            ),
        });
    }
    let cancel = async move { stop.notified().await };
    crawl_with_cancel(&client, url, &cfg, &reporter, cancel)
        .await
        .map_err(|e| format!("{e:#}"))
}

impl App {
    fn new() -> Self {
        let (tx, rx) = channel();
        let settings = load_settings();
        App {
            url: settings.url.clone(),
            out: settings.out.clone(),
            depth: settings.depth,
            jobs: settings.jobs,
            any_host: settings.any_host,
            fresh: false,
            retries: settings.retries,
            delay_ms: settings.delay_ms,
            respect_robots: settings.respect_robots,
            include: settings.include.clone(),
            exclude: settings.exclude.clone(),
            max_size: settings.max_size.clone(),
            connections: settings.connections,
            limit_rate: settings.limit_rate.clone(),
            native_engine: settings.native_engine,
            sync: settings.sync,
            rewrite_links: settings.rewrite_links,
            sha256: String::new(),
            checksums: String::new(),
            state: RunState::Idle,
            tx,
            rx,
            stop: None,
            active: Vec::new(),
            log: Vec::new(),
            saved: 0,
            failed: 0,
            skipped: 0,
            status: "Enter a URL and press Start.".to_string(),
            saved_settings: settings,
        }
    }

    fn settings(&self) -> Settings {
        Settings {
            url: self.url.clone(),
            out: self.out.clone(),
            depth: self.depth,
            jobs: self.jobs,
            any_host: self.any_host,
            retries: self.retries,
            delay_ms: self.delay_ms,
            respect_robots: self.respect_robots,
            include: self.include.clone(),
            exclude: self.exclude.clone(),
            max_size: self.max_size.clone(),
            connections: self.connections,
            limit_rate: self.limit_rate.clone(),
            native_engine: self.native_engine,
            sync: self.sync,
            rewrite_links: self.rewrite_links,
        }
    }

    fn log_line(&mut self, line: String) {
        self.log.push(line);
        if self.log.len() > MAX_LOG_LINES {
            let extra = self.log.len() - MAX_LOG_LINES;
            self.log.drain(..extra);
        }
    }

    fn start(&mut self, ctx: &egui::Context) {
        let url = match Url::parse(self.url.trim()) {
            Ok(u) if matches!(u.scheme(), "http" | "https") => u,
            _ => {
                self.status = "Please enter a valid http:// or https:// URL.".to_string();
                return;
            }
        };
        let max_size = match self.max_size.trim() {
            "" => None,
            text => match parse_size(text) {
                Ok(bytes) => Some(bytes),
                Err(e) => {
                    self.status = e;
                    return;
                }
            },
        };
        let rate_limit = match self.limit_rate.trim() {
            "" => None,
            text => match parse_size(text) {
                Ok(bytes) => Some(bytes),
                Err(e) => {
                    self.status = e;
                    return;
                }
            },
        };
        let expect_sha256 = match self.sha256.trim() {
            "" => None,
            text if is_sha256_hex(text) => Some(text.to_ascii_lowercase()),
            _ => {
                self.status = "A SHA-256 is 64 hexadecimal digits.".to_string();
                return;
            }
        };
        let filters = match Filters::new(
            &pattern_lines(&self.include),
            &pattern_lines(&self.exclude),
            max_size,
        ) {
            Ok(filters) => filters,
            Err(e) => {
                self.status = format!("{e:#}");
                return;
            }
        };
        let cfg = Config {
            max_depth: self.depth,
            out: PathBuf::from(self.out.trim()),
            jobs: self.jobs,
            any_host: self.any_host,
            fresh: self.fresh,
            retry: RetryPolicy {
                max_attempts: self.retries.saturating_add(1),
                ..RetryPolicy::default()
            },
            delay: Duration::from_millis(self.delay_ms),
            respect_robots: self.respect_robots,
            filters,
            connections: self.connections,
            rate_limit,
            sync: self.sync,
            expect_sha256,
            checksums: Default::default(), // loaded when the crawl starts
            rewrite_links: self.rewrite_links,
        };
        self.fresh = false; // "start over" applies to one run only
        self.saved = 0;
        self.failed = 0;
        self.skipped = 0;
        self.active.clear();
        self.state = RunState::Running;
        self.status = "Running...".to_string();

        let stop = Arc::new(Notify::new());
        self.stop = Some(stop.clone());
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let checksums_source = self.checksums.trim().to_string();
        let engine = if self.native_engine {
            Engine::Native
        } else {
            Engine::Reqwest
        };

        std::thread::spawn(move || {
            let reporter = ChannelReporter {
                tx: tx.clone(),
                ctx: ctx.clone(),
            };
            let result = match tokio::runtime::Runtime::new() {
                Ok(rt) => rt.block_on(run_crawl(
                    url,
                    cfg,
                    checksums_source,
                    engine,
                    reporter,
                    stop,
                )),
                Err(e) => Err(format!("could not start the async runtime: {e}")),
            };
            let _ = tx.send(Msg::Finished(result));
            ctx.request_repaint();
        });
    }

    /// Re-hashes the files of the output folder in the background.
    fn check_files(&mut self, ctx: &egui::Context) {
        let out = PathBuf::from(self.out.trim());
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        self.status = "Checking saved files...".to_string();
        std::thread::spawn(move || {
            let text = match manifest::verify(&out) {
                Ok(r) if r.checked == 0 => "No recorded files in this folder.".to_string(),
                Ok(r) if r.is_clean() => format!("All {} saved files are intact.", r.checked),
                Ok(r) => {
                    let mut text = format!(
                        "{} checked: {} ok, {} changed, {} missing.",
                        r.checked,
                        r.ok,
                        r.changed.len(),
                        r.missing.len()
                    );
                    for path in r.changed.iter().take(5) {
                        text.push_str(&format!(" CHANGED {path}."));
                    }
                    for path in r.missing.iter().take(5) {
                        text.push_str(&format!(" MISSING {path}."));
                    }
                    text
                }
                Err(e) => format!("Could not check the files: {e}"),
            };
            let _ = tx.send(Msg::Checked(text));
            ctx.request_repaint();
        });
    }

    fn pause(&mut self) {
        if let Some(stop) = &self.stop {
            stop.notify_one();
            self.state = RunState::Pausing;
            self.status = "Pausing...".to_string();
        }
    }

    fn apply(&mut self, update: Update) {
        match update {
            Update::Resuming { done, pending } => {
                self.skipped = done;
                self.log_line(format!("Resuming: {done} already done, {pending} to go"));
            }
            Update::Started { url } => {
                let name = file_name_from_url(&url);
                self.active.push(Active {
                    url,
                    name,
                    downloaded: 0,
                    total: None,
                });
            }
            Update::Progress {
                url,
                downloaded,
                total,
            } => {
                if let Some(a) = self.active.iter_mut().find(|a| a.url == url) {
                    a.downloaded = downloaded;
                    a.total = total;
                }
            }
            Update::Saved { url, path } => {
                self.active.retain(|a| a.url != url);
                self.saved += 1;
                self.log_line(format!("saved {}", path.display()));
            }
            Update::Failed { url, error } => {
                self.active.retain(|a| a.url != url);
                self.failed += 1;
                self.log_line(format!("failed {url}: {error}"));
            }
            Update::Retrying {
                url,
                attempt,
                max_attempts,
                delay,
                reason,
            } => {
                self.log_line(format!(
                    "retrying {url} in {delay:.1?} (attempt {attempt}/{max_attempts}): {reason}"
                ));
            }
            Update::Excluded { url, reason } => {
                self.active.retain(|a| a.url != url);
                self.log_line(format!("skipped {url}: {reason}"));
            }
            Update::Unchanged { url } => {
                self.active.retain(|a| a.url != url);
                self.log_line(format!("unchanged {url}"));
            }
            Update::Notice { text } => {
                self.log_line(format!("Note: {text}"));
            }
        }
    }

    fn drain_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Update(update) => self.apply(update),
                Msg::Checked(text) => {
                    self.status = text.clone();
                    self.log_line(text);
                }
                Msg::Finished(result) => {
                    self.state = RunState::Idle;
                    self.stop = None;
                    self.active.clear();
                    self.status = match result {
                        Ok(s) if s.interrupted => {
                            "Paused. Press Start to resume where it stopped.".to_string()
                        }
                        Ok(s) => format!(
                            "Finished: {} downloaded, {} unchanged, {} failed, {} skipped, {} excluded.",
                            s.downloaded, s.unchanged, s.failed, s.skipped, s.excluded
                        ),
                        Err(e) => format!("Error: {e}"),
                    };
                    self.log_line(self.status.clone());
                }
            }
        }
    }

    fn controls_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.add_space(6.0);
        let idle = self.state == RunState::Idle;

        ui.add_enabled_ui(idle, |ui| {
            ui.horizontal(|ui| {
                ui.label("URL");
                ui.add(
                    egui::TextEdit::singleline(&mut self.url)
                        .hint_text("https://example.com/")
                        .desired_width(f32::INFINITY),
                );
            });
            ui.horizontal(|ui| {
                ui.label("Save to");
                ui.add(
                    egui::TextEdit::singleline(&mut self.out)
                        .desired_width(ui.available_width() - 80.0),
                );
                if ui.button("Browse").clicked() {
                    if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                        self.out = dir.display().to_string();
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label("Depth");
                ui.add(egui::DragValue::new(&mut self.depth).range(0..=10));
                ui.label("Parallel downloads");
                ui.add(egui::DragValue::new(&mut self.jobs).range(1..=16));
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.any_host, "Follow links found on other sites");
                ui.checkbox(&mut self.fresh, "Start over (ignore saved progress)");
            });
            ui.collapsing("Speed, politeness and filters", |ui| {
                ui.horizontal(|ui| {
                    ui.label("Connections per file")
                        .on_hover_text("More than 1 fetches big files in parallel segments");
                    ui.add(egui::DragValue::new(&mut self.connections).range(1..=8));
                    ui.label("Speed limit (per second)");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.limit_rate)
                            .hint_text("e.g. 2M")
                            .desired_width(70.0),
                    );
                });
                ui.separator();
                ui.checkbox(
                    &mut self.sync,
                    "Update an earlier download (fetch only what changed)",
                )
                .on_hover_text(
                    "Asks the server about every file already saved here; unchanged \
                         files are not downloaded again.",
                );
                ui.checkbox(&mut self.rewrite_links, "Make links work offline when done")
                    .on_hover_text(
                        "Points the links in the saved pages at the saved files, so the copy \
                         can be browsed without internet.",
                    );
                ui.horizontal(|ui| {
                    ui.label("Expected SHA-256 of the first file");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.sha256)
                            .hint_text("optional, 64 hex digits")
                            .desired_width(300.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("Checksums list");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.checksums)
                            .hint_text("optional: a SHA256SUMS file or its URL")
                            .desired_width(300.0),
                    )
                    .on_hover_text(
                        "Every downloaded file named in the list is checked against its \
                         SHA-256, and deleted if it does not match.",
                    );
                });
                ui.separator();
                ui.checkbox(&mut self.native_engine, "Use the built-in HTTP client")
                    .on_hover_text(
                        "Our own HTTP/1.1 implementation instead of the reqwest library. \
                         No HTTP/2. Uses http:// proxies from the environment (HTTPS_PROXY, NO_PROXY...); other kinds of proxy are left to reqwest.",
                    );
                ui.horizontal(|ui| {
                    ui.label("Retries");
                    ui.add(egui::DragValue::new(&mut self.retries).range(0..=10));
                    ui.label("Pause between requests (ms)");
                    ui.add(
                        egui::DragValue::new(&mut self.delay_ms)
                            .range(0..=60_000)
                            .speed(10.0),
                    );
                    ui.label("Largest file");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.max_size)
                            .hint_text("e.g. 20M")
                            .desired_width(70.0),
                    );
                });
                ui.checkbox(&mut self.respect_robots, "Respect robots.txt")
                    .on_hover_text("Skip what the site's robots.txt asks crawlers to leave alone");
                ui.label("Only URLs matching (regular expressions, one per line)");
                ui.add(
                    egui::TextEdit::multiline(&mut self.include)
                        .desired_rows(2)
                        .desired_width(f32::INFINITY),
                );
                ui.label("Skip URLs matching (regular expressions, one per line)");
                ui.add(
                    egui::TextEdit::multiline(&mut self.exclude)
                        .desired_rows(2)
                        .desired_width(f32::INFINITY),
                );
                ui.weak(
                    "A saved crawl keeps its old filters: tick \"Start over\" to apply new ones.",
                );
            });
        });

        ui.horizontal(|ui| {
            if ui
                .add_enabled(idle, egui::Button::new("Start / Resume"))
                .clicked()
            {
                self.start(ctx);
            }
            if ui
                .add_enabled(self.state == RunState::Running, egui::Button::new("Pause"))
                .clicked()
            {
                self.pause();
            }
            if ui
                .add_enabled(idle, egui::Button::new("Check saved files"))
                .on_hover_text(
                    "Re-reads the saved files and compares them with their recorded SHA-256",
                )
                .clicked()
            {
                self.check_files(ctx);
            }
        });
        ui.add_space(6.0);
    }

    fn downloads_ui(&self, ui: &mut egui::Ui) {
        ui.heading("In progress");
        // Each scroll area gets its own id scope, otherwise egui reports an id clash
        ui.push_id("active_list", |ui| {
            egui::ScrollArea::vertical()
                .max_height(220.0)
                .show(ui, |ui| {
                    if self.active.is_empty() {
                        ui.weak("Nothing downloading right now.");
                    }
                    for a in &self.active {
                        ui.label(&a.name);
                        match a.total {
                            Some(total) if total > 0 => {
                                let fraction = (a.downloaded as f32 / total as f32).clamp(0.0, 1.0);
                                ui.add(egui::ProgressBar::new(fraction).text(format!(
                                    "{} / {}",
                                    human(a.downloaded),
                                    human(total)
                                )));
                            }
                            _ => {
                                ui.add(
                                    egui::ProgressBar::new(0.0)
                                        .text(human(a.downloaded))
                                        .animate(true),
                                );
                            }
                        }
                    }
                });
        });
    }

    fn log_ui(&self, ui: &mut egui::Ui) {
        ui.heading("Log");
        ui.push_id("log_list", |ui| {
            egui::ScrollArea::vertical()
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for line in &self.log {
                        ui.monospace(line);
                    }
                });
        });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_messages();

        egui::TopBottomPanel::top("controls").show(ctx, |ui| {
            self.controls_ui(ui, ctx);
        });
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.add_space(2.0);
            ui.label(format!(
                "{}    saved {}   failed {}   skipped {}",
                self.status, self.saved, self.failed, self.skipped
            ));
            ui.add_space(2.0);
        });
        egui::CentralPanel::default().show(ctx, |ui| {
            self.downloads_ui(ui);
            ui.separator();
            self.log_ui(ui);
        });

        // Remember the settings, but not on every keystroke: wait until typing stops
        if !ctx.wants_keyboard_input() {
            let current = self.settings();
            if current != self.saved_settings {
                save_settings(&current);
                self.saved_settings = current;
            }
        }
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_icon(std::sync::Arc::new(icon::icon_data()))
            .with_inner_size([780.0, 580.0])
            .with_min_inner_size([560.0, 400.0]),
        ..Default::default()
    };
    eframe::run_native(
        "MyDownloader",
        options,
        Box::new(|_cc| Ok(Box::new(App::new()))),
    )
}
