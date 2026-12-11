use std::time::Duration;

use anyhow::Result;
use indicatif::{ProgressBar, ProgressStyle};

pub struct ProgressReporter {
    bar: ProgressBar,
}

impl ProgressReporter {
    pub fn new(total_frames: Option<u64>, message: String) -> Result<Self> {
        let bar = total_frames
            .map(ProgressBar::new)
            .unwrap_or_else(ProgressBar::new_spinner);
        let template = if total_frames.is_some() {
            "{spinner:.green} [{elapsed_precise}] [{bar:32.cyan/blue}] {pos}/{len} frames {msg}"
        } else {
            "{spinner:.green} [{elapsed_precise}] {pos} frames {msg}"
        };
        bar.set_style(ProgressStyle::with_template(template)?);
        bar.enable_steady_tick(Duration::from_millis(100));
        bar.set_message(message);
        Ok(Self { bar })
    }

    pub fn inc(&self) {
        self.bar.inc(1);
    }

    pub fn finish(&self, message: String) {
        self.bar.finish_with_message(message);
    }
}
