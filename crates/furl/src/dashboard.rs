//! The live view of a running download: one bar for the whole file, and a
//! lane for each chunk that is being downloaded right now.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use console::Term;
use furl_core::{ChunkLayout, ProgressReporter, RemoteFile};
use indicatif::{HumanBytes, MultiProgress, ProgressBar, ProgressStyle};

/// Terminals narrower than this only get the bar for the whole file.
const MIN_WIDTH_FOR_LANES: u16 = 80;
/// Terminal rows that lanes never use: the two lines of the total bar, and one
/// spare so the line above the dashboard stays visible.
const RESERVED_ROWS: u16 = 3;

/// Shows the progress of one download on stderr.
///
/// The number of lines depends on the number of workers and never exceeds the
/// terminal height, however many chunks the file has. When stderr is not a
/// terminal, it logs plain lines instead.
///
/// Clones share the same view, so one can be given to the downloader and
/// another kept to [`close`](Self::close) it.
#[derive(Clone)]
pub struct Dashboard {
    multi: MultiProgress,
    compact: bool,
    /// Rows and columns of the terminal, `None` to ask it.
    size: Option<(u16, u16)>,
    view: Arc<Mutex<Option<View>>>,
}

/// What exists once the size and the layout of the download are known.
struct View {
    total: ProgressBar,
    /// The chunk each worker is on. Workers pull chunks from a queue, so the
    /// engine reports chunk numbers only; a chunk takes the first free lane
    /// and gives it back when it is finished.
    lanes: Vec<Option<ActiveChunk>>,
    /// Bars of the first lanes, as many as fit the terminal.
    bars: Vec<ProgressBar>,
    chunks: usize,
    started: usize,
    finished: usize,
    log: Option<Log>,
}

struct ActiveChunk {
    index: usize,
    downloaded: u64,
}

impl Dashboard {
    /// With `compact`, only the bar for the whole file is shown.
    pub fn new(compact: bool) -> Self {
        Self::with_multi(MultiProgress::new(), compact, None)
    }

    fn with_multi(multi: MultiProgress, compact: bool, size: Option<(u16, u16)>) -> Self {
        Self {
            multi,
            compact,
            size,
            view: Arc::default(),
        }
    }

    /// Ends the live view. The bar for the whole file stays on screen.
    pub fn close(&self) {
        if let Some(mut view) = self.view.lock().unwrap().take() {
            for bar in &view.bars {
                bar.finish_and_clear();
            }
            // after a failure, the workers were stopped halfway
            view.lanes.fill_with(|| None);
            view.update_counters();
            view.total.abandon();
        }
    }

    fn open(&self, size: Option<u64>, chunks: usize, workers: usize) {
        let (rows, columns) = self.size.unwrap_or_else(|| Term::stderr().size());
        let compact = self.compact || columns < MIN_WIDTH_FOR_LANES;

        let total = self.multi.add(match size {
            Some(size) => ProgressBar::new(size),
            None => ProgressBar::no_length(),
        });
        total.set_style(total_style(size.is_some(), compact));

        // a single lane would only repeat the total bar
        let visible = if compact || workers < 2 {
            0
        } else {
            workers.min(rows.saturating_sub(RESERVED_ROWS).into())
        };
        let bars = (1..=visible)
            .map(|number| {
                let bar = self.multi.add(ProgressBar::new(0));
                bar.set_style(lane_style());
                bar.set_prefix(format!("#{number}"));
                bar
            })
            .collect();

        let log = self.multi.is_hidden().then(|| Log::new(size));
        if log.is_none() {
            // keeps the speed and the time left current when no data arrives
            total.enable_steady_tick(Duration::from_millis(100));
        } else if size.is_some() {
            eprintln!("Created {chunks} chunks for download");
        }

        let view = View {
            total,
            lanes: (0..workers).map(|_| None).collect(),
            bars,
            chunks,
            started: 0,
            finished: 0,
            log,
        };
        view.update_counters();
        *self.view.lock().unwrap() = Some(view);
    }
}

impl View {
    fn update_counters(&self) {
        let active = self.lanes.iter().flatten().count();
        self.total.set_message(format!(
            "workers {active}/{}   chunks {}/{}",
            self.lanes.len(),
            self.finished,
            self.chunks
        ));
    }

    fn lane_of(&self, chunk_index: usize) -> Option<usize> {
        self.lanes
            .iter()
            .position(|lane| lane.as_ref().is_some_and(|c| c.index == chunk_index))
    }

    fn start(&mut self, chunk_index: usize, total_bytes: u64) {
        let Some(lane) = self.lanes.iter().position(Option::is_none) else {
            return;
        };
        self.lanes[lane] = Some(ActiveChunk {
            index: chunk_index,
            downloaded: 0,
        });
        self.started += 1;
        if let Some(bar) = self.bars.get(lane) {
            bar.set_length(total_bytes);
            bar.set_position(0);
        }
        self.update_counters();
    }

    fn progress(&mut self, chunk_index: usize, bytes_downloaded: u64) {
        let Some(lane) = self.lane_of(chunk_index) else {
            return;
        };
        if let Some(chunk) = &mut self.lanes[lane] {
            self.total
                .inc(bytes_downloaded.saturating_sub(chunk.downloaded));
            chunk.downloaded = bytes_downloaded;
        }
        if let Some(bar) = self.bars.get(lane) {
            bar.set_position(bytes_downloaded);
        }
        if let Some(line) = self
            .log
            .as_mut()
            .and_then(|log| log.line_at(self.total.position()))
        {
            eprintln!("{line}");
        }
    }

    fn finish(&mut self, chunk_index: usize) {
        let Some(lane) = self.lane_of(chunk_index) else {
            return;
        };
        self.lanes[lane] = None;
        self.finished += 1;
        // the worker has nothing left to do, so its lane stays empty
        if self.started == self.chunks
            && let Some(bar) = self.bars.get(lane)
        {
            bar.finish_and_clear();
        }
        self.update_counters();
    }
}

impl ProgressReporter for Dashboard {
    fn on_plan(&self, remote: &RemoteFile, layout: &ChunkLayout) {
        self.open(remote.size, layout.chunks, layout.workers);
    }

    fn on_start(&self, chunk_index: usize, total_bytes: u64) {
        if let Some(view) = self.view.lock().unwrap().as_mut() {
            view.start(chunk_index, total_bytes);
        }
    }

    fn on_progress(&self, chunk_index: usize, bytes_downloaded: u64) {
        if let Some(view) = self.view.lock().unwrap().as_mut() {
            view.progress(chunk_index, bytes_downloaded);
        }
    }

    fn on_finish(&self, chunk_index: usize) {
        if let Some(view) = self.view.lock().unwrap().as_mut() {
            view.finish(chunk_index);
        }
    }
}

/// Progress for output that can't be redrawn, such as a CI log: a line for
/// every 10%. Nothing is logged when the size is unknown.
struct Log {
    size: u64,
    next_percent: u64,
}

impl Log {
    fn new(size: Option<u64>) -> Self {
        Self {
            size: size.unwrap_or(0),
            next_percent: 10,
        }
    }

    /// The line to print now that `position` bytes have arrived, if any.
    fn line_at(&mut self, position: u64) -> Option<String> {
        if self.size == 0 {
            return None;
        }
        // u128: a size in the exabytes would overflow otherwise
        let percent = (u128::from(position) * 100 / u128::from(self.size)) as u64;
        if percent < self.next_percent {
            return None;
        }
        self.next_percent = percent / 10 * 10 + 10;
        Some(format!(
            "{percent:>3}%  {} of {}",
            HumanBytes(position),
            HumanBytes(self.size)
        ))
    }
}

fn total_style(size_known: bool, compact: bool) -> ProgressStyle {
    let template = match (size_known, compact) {
        (true, false) => {
            "{wide_bar:.cyan/blue} {binary_bytes}/{binary_total_bytes} ({percent}%)\n\
             {binary_bytes_per_sec}   ETA {eta}   {msg}"
        }
        (true, true) => "{wide_bar:.cyan/blue} {percent}% {binary_bytes_per_sec}",
        (false, _) => "{spinner:.cyan} {binary_bytes} downloaded   {binary_bytes_per_sec}",
    };
    ProgressStyle::with_template(template)
        .unwrap()
        .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏")
}

fn lane_style() -> ProgressStyle {
    ProgressStyle::with_template(
        "{prefix:>4} {wide_bar:.green/black} {binary_bytes:>10}/{binary_total_bytes:<10}",
    )
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use indicatif::{InMemoryTerm, ProgressDrawTarget};

    const MIB: u64 = 1024 * 1024;

    fn dashboard(rows: u16, columns: u16, compact: bool) -> (Dashboard, InMemoryTerm) {
        let term = InMemoryTerm::new(rows, columns);
        // no frame rate limit, so every change is on screen at once
        let target = ProgressDrawTarget::term_like(Box::new(term.clone()));
        let multi = MultiProgress::with_draw_target(target);
        let dashboard = Dashboard::with_multi(multi, compact, Some((rows, columns)));
        (dashboard, term)
    }

    /// Draws the total bar now rather than at its next tick, and returns what
    /// is on screen.
    fn redraw(dashboard: &Dashboard, term: &InMemoryTerm) -> Vec<String> {
        dashboard
            .view
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .update_counters();
        lines(term)
    }

    fn lines(term: &InMemoryTerm) -> Vec<String> {
        term.contents().lines().map(str::to_owned).collect()
    }

    /// Runs `chunks` chunks of 10 MiB through `workers` workers and returns the
    /// most lines that were on screen at any time.
    fn run(dashboard: &Dashboard, term: &InMemoryTerm, chunks: usize, workers: usize) -> usize {
        dashboard.open(Some(chunks as u64 * 10 * MIB), chunks, workers);
        for index in 0..workers {
            dashboard.on_start(index, 10 * MIB);
        }
        let mut most = 0;
        for index in 0..chunks {
            dashboard.on_progress(index, 4 * MIB);
            most = most.max(lines(term).len());
            assert!(
                term.contents()
                    .contains(&format!("chunks {index}/{chunks}")),
                "the counters are missing:\n{}",
                term.contents()
            );
            dashboard.on_progress(index, 10 * MIB);
            dashboard.on_finish(index);
            if index + workers < chunks {
                dashboard.on_start(index + workers, 10 * MIB);
            }
        }
        most
    }

    // https://github.com/ghimiresdp/furl-cli/issues/43
    #[test]
    fn many_chunks_fit_a_small_terminal() {
        let (dashboard, term) = dashboard(20, 100, false);

        // two lines for the total, and one per worker
        assert_eq!(run(&dashboard, &term, 100, 4), 6);

        let screen = term.contents();
        assert!(
            screen.contains("1000.00 MiB/1000.00 MiB (100%)"),
            "{screen}"
        );
        assert!(screen.contains("chunks 100/100"), "{screen}");
    }

    #[test]
    fn many_workers_fit_a_small_terminal() {
        let (dashboard, term) = dashboard(20, 100, false);

        // 17 of the 64 lanes are shown; all of them count towards the total
        assert_eq!(run(&dashboard, &term, 200, 64), 19);
        assert!(term.contents().contains("(100%)"), "{}", term.contents());
    }

    #[test]
    fn a_terminal_with_hardly_any_rows_keeps_the_total() {
        let (dashboard, term) = dashboard(2, 100, false);
        assert_eq!(run(&dashboard, &term, 10, 4), 2);
    }

    #[test]
    fn a_finished_chunk_gives_its_lane_to_the_next_one() {
        let (dashboard, term) = dashboard(20, 100, false);
        dashboard.open(Some(30 * MIB), 3, 2);
        dashboard.on_start(0, 10 * MIB);
        dashboard.on_start(1, 10 * MIB);
        dashboard.on_progress(0, 10 * MIB);
        dashboard.on_progress(1, 3 * MIB);
        dashboard.on_finish(0);
        dashboard.on_start(2, 10 * MIB);
        dashboard.on_progress(2, MIB);

        let screen = redraw(&dashboard, &term);
        assert_eq!(screen.len(), 4, "{screen:#?}");
        assert!(
            screen[0].contains("14.00 MiB/30.00 MiB (47%)"),
            "{screen:#?}"
        );
        assert!(
            screen[1].contains("workers 2/2   chunks 1/3"),
            "{screen:#?}"
        );
        assert!(screen[2].contains("#1") && screen[2].contains(" 1.00 MiB/10.00 MiB"));
        assert!(screen[3].contains("#2") && screen[3].contains(" 3.00 MiB/10.00 MiB"));
    }

    #[test]
    fn compact_and_narrow_terminals_show_one_line() {
        for (columns, compact) in [(100, true), (60, false)] {
            let (dashboard, term) = dashboard(20, columns, compact);
            dashboard.open(Some(20 * MIB), 2, 2);
            dashboard.on_start(0, 10 * MIB);
            dashboard.on_progress(0, 5 * MIB);

            let screen = redraw(&dashboard, &term);
            assert_eq!(screen.len(), 1, "{screen:#?}");
            assert!(screen[0].contains("25%"), "{screen:#?}");
        }
    }

    #[test]
    fn unknown_size_shows_the_bytes_received() {
        let (dashboard, term) = dashboard(20, 100, false);
        dashboard.open(None, 1, 1);
        dashboard.on_start(0, 0);
        dashboard.on_progress(0, 3 * MIB);

        let screen = redraw(&dashboard, &term);
        assert_eq!(screen.len(), 1, "{screen:#?}");
        assert!(screen[0].contains("3.00 MiB downloaded"), "{screen:#?}");
    }

    #[test]
    fn closing_a_failed_download_removes_the_lanes() {
        let (dashboard, term) = dashboard(20, 100, false);
        dashboard.open(Some(20 * MIB), 2, 2);
        dashboard.on_start(0, 10 * MIB);
        dashboard.on_start(1, 10 * MIB);
        dashboard.on_progress(0, 5 * MIB);
        dashboard.close();

        let screen = term.contents();
        assert!(screen.contains("5.00 MiB/20.00 MiB (25%)"), "{screen}");
        assert!(!screen.contains('#'), "{screen}");
        assert!(screen.contains("workers 0/2"), "{screen}");
    }

    #[test]
    fn log_prints_a_line_for_every_ten_percent() {
        let mut log = Log::new(Some(1000));
        assert_eq!(log.line_at(99), None);
        assert_eq!(log.line_at(100).unwrap(), " 10%  100 B of 1000 B");
        assert_eq!(log.line_at(199), None);
        // steps that were skipped are not caught up on
        assert_eq!(log.line_at(456).unwrap(), " 45%  456 B of 1000 B");
        assert_eq!(log.line_at(499), None);
        assert_eq!(log.line_at(1000).unwrap(), "100%  1000 B of 1000 B");
        assert_eq!(log.line_at(1000), None);

        assert_eq!(Log::new(None).line_at(5000), None);
    }
}
