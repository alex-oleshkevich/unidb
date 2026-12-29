use std::time::{Duration, Instant};

const FRAMES: usize = 240;

#[derive(Default)]
pub struct FrameStats {
    render_started: Option<Instant>,
    durations: Vec<Duration>,
}

impl FrameStats {
    pub fn begin(&mut self) {
        self.render_started = Some(Instant::now());
    }

    pub fn end(&mut self) {
        let Some(render_started) = self.render_started.take() else {
            return;
        };

        self.durations.push(render_started.elapsed());
        if self.durations.len() < FRAMES {
            return;
        }

        self.durations.sort_unstable();
        eprintln!(
            "{FRAMES} frames: p50 {:.1?}, p99 {:.1?}, max {:.1?}",
            self.durations[FRAMES / 2],
            self.durations[FRAMES * 99 / 100],
            self.durations[FRAMES - 1],
        );
        self.durations.clear();
    }
}
