//! The desktop window: paste a link, pick a folder, watch the speed.

use crate::download::{self, Destination, Options};
use crate::progress::Progress;
use eframe::egui;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Numbers the window reads on every frame. The download writes them from
/// other threads, so the window never waits for a lock to show progress.
#[derive(Default)]
struct Counters {
    name: Mutex<String>,
    total: AtomicU64,
    done: AtomicU64,
    running: AtomicBool,
}

/// Progress that goes into the window.
struct WindowProgress(Arc<Counters>);

impl Progress for WindowProgress {
    fn start(&self, name: &str, total: Option<u64>, already_done: u64) {
        if let Ok(mut guard) = self.0.name.lock() {
            *guard = name.to_string();
        }
        self.0.total.store(total.unwrap_or(0), Ordering::Relaxed);
        self.0.done.store(already_done, Ordering::Relaxed);
        self.0.running.store(true, Ordering::Relaxed);
    }

    fn set_total(&self, total: u64) {
        self.0.total.store(total, Ordering::Relaxed);
    }

    fn reset(&self) {
        self.0.done.store(0, Ordering::Relaxed);
    }

    fn add(&self, bytes: u64) {
        self.0.done.fetch_add(bytes, Ordering::Relaxed);
    }

    fn finish(&self) {
        self.0.running.store(false, Ordering::SeqCst);
    }

    fn stop(&self) {
        self.0.running.store(false, Ordering::SeqCst);
    }
}

struct App {
    runtime: tokio::runtime::Runtime,
    client: reqwest::Client,
    url: String,
    folder: PathBuf,
    counters: Arc<Counters>,
    cancel: Arc<AtomicBool>,
    busy: bool,
    outcome: Arc<Mutex<Option<Result<String, String>>>>,
    status: String,
    is_error: bool,
    last_sample: Instant,
    last_done: u64,
    speed: f64,
    link_has_focus: bool,
}

impl App {
    fn new(_cc: &eframe::CreationContext<'_>) -> anyhow::Result<Self> {
        let runtime = download::build_runtime()?;
        let client =
            download::build_client(download::default_connections(), Duration::from_secs(20))?;

        Ok(Self {
            runtime,
            client,
            url: String::new(),
            folder: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            counters: Arc::new(Counters::default()),
            cancel: Arc::new(AtomicBool::new(false)),
            busy: false,
            outcome: Arc::new(Mutex::new(None)),
            status: String::new(),
            is_error: false,
            last_sample: Instant::now(),
            last_done: 0,
            speed: 0.0,
            link_has_focus: false,
        })
    }

    fn start(&mut self) {
        let url = self.url.trim().to_string();
        if url.is_empty() {
            self.status = "Paste a link first.".to_string();
            self.is_error = true;
            return;
        }
        if !url.starts_with("http://") && !url.starts_with("https://") {
            self.status = "The link must start with http:// or https://".to_string();
            self.is_error = true;
            return;
        }

        self.status = String::new();
        self.is_error = false;
        self.busy = true;
        self.speed = 0.0;
        self.last_done = 0;
        self.last_sample = Instant::now();
        self.counters.total.store(0, Ordering::Relaxed);
        self.counters.done.store(0, Ordering::Relaxed);
        if let Ok(mut guard) = self.counters.name.lock() {
            guard.clear();
        }

        self.cancel.store(false, Ordering::SeqCst);
        let cancel = self.cancel.clone();
        let folder = self.folder.clone();
        let client = self.client.clone();
        let counters = self.counters.clone();
        let outcome = self.outcome.clone();
        let opts = Arc::new(Options::with_progress(Arc::new(WindowProgress(counters))));

        self.runtime.spawn(async move {
            let result = download::download(
                &client,
                &url,
                Destination::InDir(folder),
                &opts,
                cancel,
            )
            .await;
            let message = match result {
                Ok(path) => Ok(path.display().to_string()),
                Err(err) => Err(format!("{err:#}")),
            };
            if let Ok(mut guard) = outcome.lock() {
                *guard = Some(message);
            }
        });
    }

    /// Pick up the result of a finished download.
    fn poll(&mut self) {
        let finished = self
            .outcome
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(result) = finished {
            self.busy = false;
            self.speed = 0.0;
            match result {
                Ok(path) => {
                    self.status = format!("Saved to {path}");
                    self.is_error = false;
                }
                Err(err) => {
                    self.status = err;
                    self.is_error = true;
                }
            }
        }
    }

    /// Speed from the change in bytes over the last moment.
    fn sample_speed(&mut self) {
        let done = self.counters.done.load(Ordering::Relaxed);
        let elapsed = self.last_sample.elapsed();
        if elapsed >= Duration::from_millis(250) {
            let delta = done.saturating_sub(self.last_done) as f64;
            let rate = delta / elapsed.as_secs_f64();
            self.speed = if self.speed <= 0.0 {
                rate
            } else {
                // Smooth it, so the number does not jump up and down.
                self.speed * 0.6 + rate * 0.4
            };
            self.last_done = done;
            self.last_sample = Instant::now();
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll();
        self.sample_speed();

        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(6.0);
            ui.heading("IDM download");
            ui.add_space(10.0);

            ui.label("Link");
            let link = ui.add(
                egui::TextEdit::singleline(&mut self.url)
                    .hint_text("https://example.com/file.zip")
                    .desired_width(f32::INFINITY),
            );
            // Put the cursor in the link box at start, so Ctrl+V works at once.
            if !self.link_has_focus {
                link.request_focus();
                self.link_has_focus = true;
            }
            ui.add_space(10.0);

            ui.label("Folder");
            ui.horizontal(|ui| {
                ui.label(self.folder.display().to_string());
                if ui.button("Choose folder...").clicked() {
                    if let Some(folder) = rfd::FileDialog::new()
                        .set_directory(&self.folder)
                        .pick_folder()
                    {
                        self.folder = folder;
                    }
                }
            });
            ui.add_space(14.0);

            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!self.busy, egui::Button::new("Download"))
                    .clicked()
                {
                    self.start();
                }
                if ui
                    .add_enabled(self.busy, egui::Button::new("Stop"))
                    .clicked()
                {
                    self.cancel.store(true, Ordering::SeqCst);
                    self.status = "Stopping, progress is saved.".to_string();
                    self.is_error = false;
                }
            });

            let total = self.counters.total.load(Ordering::Relaxed);
            let done = self.counters.done.load(Ordering::Relaxed);
            if self.busy || done > 0 || total > 0 {
                ui.add_space(14.0);
                let name = self
                    .counters
                    .name
                    .lock()
                    .map(|guard| guard.clone())
                    .unwrap_or_default();
                if !name.is_empty() {
                    ui.label(egui::RichText::new(name).strong());
                }

                let fraction = if total > 0 {
                    (done as f32 / total as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let text = if total > 0 {
                    format!(
                        "{} of {}  ({:.0}%)",
                        human_bytes(done),
                        human_bytes(total),
                        fraction * 100.0
                    )
                } else {
                    format!("{} downloaded", human_bytes(done))
                };
                ui.add(egui::ProgressBar::new(fraction).text(text));
                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    ui.label(format!("Speed: {}/s", human_bytes(self.speed as u64)));
                    if total > 0 && self.speed > 1024.0 {
                        let left = total.saturating_sub(done) as f64 / self.speed;
                        ui.label(format!("Time left: {}", human_time(left as u64)));
                    }
                });
            }

            ui.add_space(10.0);
            if !self.status.is_empty() {
                let text = egui::RichText::new(&self.status);
                ui.label(if self.is_error {
                    text.color(egui::Color32::from_rgb(200, 60, 60))
                } else {
                    text
                });
            }
        });

        if self.busy {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
    }
}

/// Start the window and wait until the user closes it.
pub fn run() -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        // The glow renderer only, on purpose: wgpu is not in the build at all.
        renderer: eframe::Renderer::Glow,
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([640.0, 380.0])
            .with_min_inner_size([520.0, 320.0])
            .with_title("IDM - Internet Download Manager"),
        centered: true,
        ..Default::default()
    };

    eframe::run_native("IDM", options, Box::new(|cc| Ok(Box::new(App::new(cc)?))))
        .map_err(|err| anyhow::anyhow!("cannot open the window: {err}"))
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn human_time(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds} s")
    } else if seconds < 3600 {
        format!("{} min {} s", seconds / 60, seconds % 60)
    } else {
        format!("{} h {} min", seconds / 3600, (seconds % 3600) / 60)
    }
}
