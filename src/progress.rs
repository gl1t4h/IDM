//! Where download progress goes: the terminal bar, or the window.

use indicatif::{ProgressBar, ProgressStyle};
use std::sync::Mutex;

/// A download reports its progress here. The command line uses a terminal
/// bar; the window uses its own counters.
pub trait Progress: Send + Sync {
    /// A download starts. `total` is `None` when the server gives no size.
    fn start(&self, name: &str, total: Option<u64>, already_done: u64);
    /// The server told us the size after the download started.
    fn set_total(&self, total: u64);
    /// Back to zero, for a retry that starts the file again.
    fn reset(&self);
    /// More bytes arrived.
    fn add(&self, bytes: u64);
    /// The download is complete.
    fn finish(&self);
    /// The download stopped before the end.
    fn stop(&self);
}

/// Progress on the terminal.
pub struct ConsoleProgress {
    quiet: bool,
    bar: Mutex<Option<ProgressBar>>,
}

impl ConsoleProgress {
    pub fn new(quiet: bool) -> Self {
        Self {
            quiet,
            bar: Mutex::new(None),
        }
    }

    fn with_bar<F: FnOnce(&ProgressBar)>(&self, action: F) {
        if let Some(bar) = self.bar.lock().ok().and_then(|guard| guard.clone()) {
            action(&bar);
        }
    }
}

impl Progress for ConsoleProgress {
    fn start(&self, name: &str, total: Option<u64>, already_done: u64) {
        if self.quiet {
            return;
        }
        let bar = match total {
            Some(total) => {
                let bar = ProgressBar::new(total);
                bar.set_style(
                    ProgressStyle::with_template("{msg}\n{bar:44.cyan/blue} {bytes:>10} / {total_bytes:>10}  {bytes_per_sec:>11}  ETA {eta:>5}")
                        .unwrap_or_else(|_| ProgressStyle::default_bar())
                        .progress_chars("=> "),
                );
                bar
            }
            None => {
                let bar = ProgressBar::new_spinner();
                bar.set_style(
                    ProgressStyle::with_template("{msg}  {bytes}  {bytes_per_sec}")
                        .unwrap_or_else(|_| ProgressStyle::default_spinner()),
                );
                bar
            }
        };
        bar.set_message(name.to_string());
        bar.set_position(already_done);
        if let Ok(mut guard) = self.bar.lock() {
            *guard = Some(bar);
        }
    }

    fn set_total(&self, total: u64) {
        self.with_bar(|bar| bar.set_length(total));
    }

    fn reset(&self) {
        self.with_bar(|bar| bar.set_position(0));
    }

    fn add(&self, bytes: u64) {
        self.with_bar(|bar| bar.inc(bytes));
    }

    fn finish(&self) {
        self.with_bar(|bar| bar.finish_and_clear());
        if let Ok(mut guard) = self.bar.lock() {
            *guard = None;
        }
    }

    fn stop(&self) {
        self.with_bar(|bar| bar.abandon());
        if let Ok(mut guard) = self.bar.lock() {
            *guard = None;
        }
    }
}
