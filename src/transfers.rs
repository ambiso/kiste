use anyhow::{Context, Result, ensure};
use console::{Term, measure_text_width, truncate_str};
use indicatif::{HumanBytes, MultiProgress, ProgressBar, ProgressStyle};
use std::{
    borrow::Cow,
    cell::Cell,
    io::{self, IsTerminal, Read, Write},
    sync::{
        LazyLock, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

static DISPLAY: LazyLock<MultiProgress> = LazyLock::new(MultiProgress::new);
static FILE_ROW: LazyLock<FileRow> = LazyLock::new(|| FileRow::new(Term::stderr().size().1.into()));

pub fn suspend_display<R>(f: impl FnOnce() -> R) -> R {
    DISPLAY.suspend(f)
}

#[derive(Default)]
pub struct TraceWriter(Vec<u8>);

impl Write for TraceWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.0.is_empty() {
            suspend_display(|| io::stderr().lock().write_all(&self.0))?;
            self.0.clear();
        }
        Ok(())
    }
}

impl Drop for TraceWriter {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

pub struct Transfers {
    show_bars: bool,
    total: ProgressBar,
    completed: AtomicU64,
    received: AtomicU64,
    finished_micros: AtomicU64,
    started: Instant,
    quiet: bool,
}

fn style(template: &str) -> ProgressStyle {
    ProgressStyle::with_template(template)
        .expect("valid progress template")
        .progress_chars("━╸─")
}

fn file_label(path: &str, width: usize) -> Cow<'_, str> {
    if measure_text_width(path) <= width {
        return Cow::Borrowed(path);
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    if measure_text_width(name) <= width {
        let mut suffix = name;
        for (index, _) in path.rmatch_indices('/') {
            let candidate = &path[index + 1..];
            if measure_text_width(candidate) + 2 > width {
                break;
            }
            suffix = candidate;
        }
        if measure_text_width(suffix) + 2 <= width {
            return Cow::Owned(format!("…/{suffix}"));
        }
        return Cow::Borrowed(suffix);
    }

    // Keep the beginning of a long basename and its suffix, including the extension.
    let mut suffix = "";
    for (index, _) in name.char_indices().rev() {
        let candidate = &name[index..];
        if measure_text_width(candidate) > width / 2 {
            break;
        }
        suffix = candidate;
    }
    let prefix = truncate_str(name, width - measure_text_width(suffix), "…");
    Cow::Owned(format!("{prefix}{suffix}"))
}

struct FileRow {
    label_width: usize,
    bar_width: usize,
    compact: bool,
}

impl FileRow {
    fn new(columns: usize) -> Self {
        let compact = columns < 64;
        let stats_width = if compact { 5 } else { 34 };
        // The phase, separators and brackets occupy another 16 columns.
        let available = columns.saturating_sub(16 + stats_width);
        let bar_width = (available / 3).clamp(4, 48);
        let label_width = available.saturating_sub(bar_width).clamp(6, 64);
        Self {
            label_width,
            bar_width,
            compact,
        }
    }
}

fn add_file_bar(
    name: &str,
    size: u64,
    before: Option<&ProgressBar>,
    downloading: bool,
) -> ProgressBar {
    let FileRow {
        label_width,
        bar_width,
        compact,
    } = *FILE_ROW;
    let stats = if compact {
        "{percent}%"
    } else if downloading {
        "{bytes}/{total_bytes} {bytes_per_sec}"
    } else {
        "{bytes}/{total_bytes} raw"
    };
    let style = style(&format!(
        "{{prefix:11}} {{msg:{label_width}!}} [{{bar:{bar_width}.cyan/dim}}] {stats}"
    ));
    let row = ProgressBar::hidden()
        .with_style(style)
        .with_message(file_label(name, label_width).into_owned())
        .with_prefix(if downloading {
            "Downloading"
        } else {
            "Checking"
        });
    row.set_length(size);
    match before {
        Some(total) => DISPLAY.insert_before(total, row.clone()),
        None => DISPLAY.add(row.clone()),
    };
    row.tick();
    row
}

fn clear(row: &ProgressBar) {
    row.finish_and_clear();
    DISPLAY.remove(row);
}

pub struct PushProgress(Option<ProgressBar>);

impl PushProgress {
    pub fn new(quiet: bool) -> Self {
        let row = (!quiet && io::stderr().is_terminal() && !DISPLAY.is_hidden()).then(|| {
            let row = ProgressBar::hidden()
                .with_style(style("Push · {msg}"))
                .with_message("Preparing workspace");
            DISPLAY.add(row.clone());
            row.tick();
            row
        });
        Self(row)
    }

    pub fn phase(&self, message: &'static str) {
        if let Some(row) = &self.0 {
            row.set_message(message);
        }
    }

    pub fn set_total(&self, count: usize) {
        if let Some(row) = &self.0 {
            row.set_style(style(
                "Push total [{wide_bar:.green/dim}] {pos}/{len} files · {msg}",
            ));
            row.set_length(count as u64);
        }
    }

    pub fn complete_file(&self) {
        if let Some(row) = &self.0 {
            row.inc(1);
        }
    }

    pub fn start_file(&self, path: &str, size: u64) -> Upload<'_> {
        Upload::open(path, size, self.0.is_none(), self.0.as_ref(), None)
    }
}

impl Drop for PushProgress {
    fn drop(&mut self) {
        if let Some(row) = &self.0 {
            clear(row);
        }
    }
}

impl Transfers {
    pub fn new(total: u64, quiet: bool) -> Self {
        let bar = ProgressBar::hidden();
        let show_bars = !quiet && io::stderr().is_terminal();
        if show_bars {
            bar.set_length(total);
            bar.set_style(style(
                "Download total [{wide_bar:.green/dim}] {bytes}/{total_bytes} raw {percent}%",
            ));
            DISPLAY.add(bar.clone());
            bar.tick();
        }
        Self {
            show_bars,
            total: bar,
            completed: AtomicU64::new(0),
            received: AtomicU64::new(0),
            finished_micros: AtomicU64::new(0),
            started: Instant::now(),
            quiet,
        }
    }

    pub fn start(&self, name: &str, raw: u64) -> Download<'_> {
        let bar = self
            .show_bars
            .then(|| add_file_bar(name, raw, Some(&self.total), true));
        self.download(raw, Some(raw), bar, None)
    }

    pub fn start_chunk<'a>(&'a self, file: &'a FileDownload<'a>, raw: u64) -> Download<'a> {
        let bar = self.show_bars.then(|| {
            file.bar
                .get_or_init(|| add_file_bar(file.path, file.size, Some(&self.total), true))
                .clone()
        });
        self.download(raw, None, bar, Some(file))
    }

    fn download<'a>(
        &'a self,
        raw: u64,
        size: Option<u64>,
        bar: Option<ProgressBar>,
        file: Option<&'a FileDownload<'a>>,
    ) -> Download<'a> {
        Download {
            transfers: self,
            raw,
            bar,
            file,
            size: Cell::new(size),
            position: Cell::new(0),
            credited: Cell::new(0),
            started: Instant::now(),
            done: false,
        }
    }

    pub fn start_upload<'a>(&self, name: &str, size: u64, cancelled: &'a AtomicBool) -> Upload<'a> {
        Upload::open(name, size, self.quiet, Some(&self.total), Some(cancelled))
    }

    pub fn summarize(&self, unit: &str) {
        self.total.finish_and_clear();
        if !self.quiet {
            let count = self.completed.load(Ordering::Relaxed);
            let bytes = self.received.load(Ordering::Relaxed);
            let micros = self.finished_micros.load(Ordering::Relaxed);
            let seconds = Duration::from_micros(micros).as_secs_f64();
            eprintln!(
                "Downloaded {count} {unit}  {} in {:.2}s  {}/s",
                HumanBytes(bytes),
                seconds,
                HumanBytes((bytes as f64 / seconds.max(0.001)) as u64)
            );
        }
    }
}

impl Drop for Transfers {
    fn drop(&mut self) {
        if self.show_bars {
            clear(&self.total);
        }
    }
}

pub struct FileDownload<'a> {
    path: &'a str,
    size: u64,
    remaining: AtomicUsize,
    bar: OnceLock<ProgressBar>,
}

impl<'a> FileDownload<'a> {
    pub fn new(path: &'a str, size: u64, chunks: usize) -> Self {
        Self {
            path,
            size,
            remaining: AtomicUsize::new(chunks),
            bar: OnceLock::new(),
        }
    }
}

impl Drop for FileDownload<'_> {
    fn drop(&mut self) {
        if let Some(bar) = self.bar.get().filter(|bar| !bar.is_finished()) {
            clear(bar);
        }
    }
}

pub struct Download<'a> {
    transfers: &'a Transfers,
    raw: u64,
    bar: Option<ProgressBar>,
    file: Option<&'a FileDownload<'a>>,
    size: Cell<Option<u64>>,
    position: Cell<u64>,
    credited: Cell<u64>,
    started: Instant,
    done: bool,
}

pub trait ReadProgress {
    fn start_body(&self, size: Option<u64>);
    fn advance(&self, bytes: u64);
    fn retrying(&self);
}

impl ReadProgress for Download<'_> {
    fn start_body(&self, size: Option<u64>) {
        // A retried GET starts a fresh response. Remove the previous attempt's progress.
        self.rollback();
        self.size.set(size);
        self.position.set(0);
    }

    fn advance(&self, bytes: u64) {
        let position = self.position.get() + bytes;
        self.position.set(position);
        if let Some(size) = self.size.get().filter(|&size| size != 0) {
            let credited =
                (u128::from(position.min(size)) * u128::from(self.raw) / u128::from(size)) as u64;
            self.credit(credited - self.credited.replace(credited));
        }
    }

    fn retrying(&self) {
        self.rollback();
    }
}

impl Download<'_> {
    fn rollback(&self) {
        let bytes = self.credited.replace(0);
        self.transfers.total.dec(bytes);
        if let Some(bar) = &self.bar {
            bar.dec(bytes);
        }
    }

    fn credit(&self, bytes: u64) {
        self.transfers.total.inc(bytes);
        if let Some(bar) = &self.bar {
            bar.inc(bytes);
        }
    }

    pub fn finish(mut self) {
        self.done = true;
        let bytes = self.position.get();
        self.credit(self.raw - self.credited.get());
        self.transfers.received.fetch_add(bytes, Ordering::Relaxed);
        self.transfers.completed.fetch_add(1, Ordering::Relaxed);
        self.transfers.finished_micros.fetch_max(
            self.transfers.started.elapsed().as_micros() as u64,
            Ordering::Relaxed,
        );
        let seconds = self.started.elapsed().as_secs_f64();
        tracing::debug!(
            bytes,
            raw_bytes = self.raw,
            seconds,
            bytes_per_second = bytes as f64 / seconds.max(0.001),
            "download complete"
        );
    }
}

pub fn track_read(source: impl Read, progress: &dyn ReadProgress) -> impl Read {
    TrackedReader { source, progress }
}

struct TrackedReader<'a, R> {
    source: R,
    progress: &'a dyn ReadProgress,
}

impl<R: Read> Read for TrackedReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let limit = buffer.len().min(64 * 1024);
        let count = self.source.read(&mut buffer[..limit])?;
        self.progress.advance(count as u64);
        Ok(count)
    }
}

impl Drop for Download<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.rollback();
        }
        if let Some(bar) = &self.bar
            && self
                .file
                .is_none_or(|file| self.done && file.remaining.fetch_sub(1, Ordering::Relaxed) == 1)
        {
            clear(bar);
        }
    }
}

pub struct Upload<'a> {
    bar: Option<ProgressBar>,
    cancelled: Option<&'a AtomicBool>,
    processed: Cell<u64>,
}

impl<'a> Upload<'a> {
    pub fn new(name: &str, size: u64, quiet: bool) -> Self {
        Self::open(name, size, quiet, None, None)
    }

    fn open(
        name: &str,
        size: u64,
        quiet: bool,
        before: Option<&ProgressBar>,
        cancelled: Option<&'a AtomicBool>,
    ) -> Self {
        let bar = (!quiet && io::stderr().is_terminal() && !DISPLAY.is_hidden())
            .then(|| add_file_bar(name, size, before, false));
        Self {
            bar,
            cancelled,
            processed: Cell::new(0),
        }
    }

    pub fn check_active(&self) -> Result<()> {
        ensure!(
            !self
                .cancelled
                .is_some_and(|flag| flag.load(Ordering::Relaxed)),
            "enrollment cancelled"
        );
        Ok(())
    }

    pub fn visible(&self) -> bool {
        self.bar.is_some()
    }

    pub fn phase(&self, phase: &'static str) {
        if let Some(bar) = &self.bar {
            bar.set_prefix(phase);
        }
    }

    pub fn complete_chunk(&self, raw: u64) {
        let processed = self.processed.get() + raw;
        self.processed.set(processed);
        if let Some(bar) = &self.bar {
            bar.set_position(processed);
        }
    }

    pub fn read_chunk(&self, raw: u64) -> impl ReadProgress {
        self.phase("Waiting");
        VerificationRead {
            bar: self.bar.as_ref(),
            processed: self.processed.get(),
            raw,
            size: Cell::new(None),
            position: Cell::new(0),
        }
    }

    pub fn body<R: Read>(
        &self,
        phase: &'static str,
        reader: R,
        size: u64,
        raw: u64,
    ) -> impl Read + use<R> {
        self.phase(phase);
        UploadBody {
            reader,
            bar: self.bar.clone(),
            processed: self.processed.get(),
            position: 0,
            size,
            raw,
        }
    }
}

struct VerificationRead<'a> {
    bar: Option<&'a ProgressBar>,
    processed: u64,
    raw: u64,
    size: Cell<Option<u64>>,
    position: Cell<u64>,
}

impl ReadProgress for VerificationRead<'_> {
    fn start_body(&self, size: Option<u64>) {
        self.size.set(size.filter(|size| *size != 0));
        self.position.set(0);
        if let Some(bar) = self.bar {
            bar.set_position(self.processed);
            bar.set_prefix("Reading");
        }
    }

    fn advance(&self, bytes: u64) {
        if let Some(bar) = self.bar {
            let position = self.position.get() + bytes;
            self.position.set(position);
            let raw = if let Some(size) = self.size.get() {
                (u128::from(position.min(size)) * u128::from(self.raw) / u128::from(size)) as u64
            } else {
                // Without Content-Length, count the encoded bytes until verification completes.
                position.min(self.raw)
            };
            bar.set_position(self.processed + raw);
        }
    }

    fn retrying(&self) {
        if let Some(bar) = self.bar {
            bar.set_position(self.processed);
            bar.set_prefix("Retrying");
        }
    }
}

impl Drop for Upload<'_> {
    fn drop(&mut self) {
        if let Some(bar) = &self.bar {
            clear(bar);
        }
    }
}

struct UploadBody<R> {
    reader: R,
    bar: Option<ProgressBar>,
    processed: u64,
    position: u64,
    size: u64,
    raw: u64,
}

impl<R: Read> Read for UploadBody<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let limit = buffer.len().min(64 * 1024);
        let count = self.reader.read(&mut buffer[..limit])?;
        if self.raw != 0
            && count != 0
            && let Some(bar) = &self.bar
        {
            self.position += count as u64;
            let raw =
                (u128::from(self.position) * u128::from(self.raw) / u128::from(self.size)) as u64;
            bar.set_position(self.processed + raw);
        }
        Ok(count)
    }
}

/// The caller can check the lease while waiting for a worker to produce a result.
pub fn parallel<T: Send, R: Send>(
    jobs: u8,
    items: impl ExactSizeIterator<Item = T> + Send,
    worker: impl Fn(T, &AtomicBool) -> Result<R> + Sync,
    mut consume: impl FnMut(R) -> Result<()>,
    tick: impl Fn() -> Result<()>,
) -> Result<()> {
    let workers = items.len().min(usize::from(jobs));
    let span = tracing::debug_span!("transfer_batch", workers);
    let _guard = span.enter();
    let items = Mutex::new(items);
    let cancelled = AtomicBool::new(false);
    thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(0);
        for _ in 0..workers {
            let tx = tx.clone();
            let (items, worker, cancelled, span) = (&items, &worker, &cancelled, &span);
            scope.spawn(move || {
                let _guard = span.enter();
                while !cancelled.load(Ordering::Relaxed) {
                    let item = items.lock().expect("transfer queue lock poisoned").next();
                    let Some(item) = item else { break };
                    let result = worker(item, cancelled);
                    let failed = result.is_err();
                    if tx.send(result).is_err() || failed {
                        break;
                    }
                }
            });
        }
        drop(tx);
        let result: Result<()> = (|| loop {
            tick()?;
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(result) => consume(result?)?,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            }
        })();
        cancelled.store(true, Ordering::Relaxed);
        drop(rx);
        result.context("transfer batch")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_tracks_partial_reads_and_rolls_back_retries() {
        let bar = ProgressBar::hidden();
        let progress = Upload {
            bar: Some(bar.clone()),
            cancelled: None,
            processed: Cell::new(100),
        };
        let download = progress.read_chunk(1000);
        assert_eq!(bar.prefix(), "Waiting");

        download.start_body(Some(500));
        let mut reader = track_read(&[0; 500][..], &download);
        reader.read_exact(&mut [0; 250]).unwrap();
        assert_eq!(bar.prefix(), "Reading");
        assert_eq!(bar.position(), 600);

        download.retrying();
        assert_eq!(bar.prefix(), "Retrying");
        assert_eq!(bar.position(), 100);
        download.start_body(None);
        track_read(&[0; 500][..], &download)
            .read_exact(&mut [0; 250])
            .unwrap();
        assert_eq!(bar.position(), 350);

        progress.complete_chunk(1000);
        assert_eq!(bar.position(), 1100);
    }

    #[test]
    fn file_labels_shorten_directories_before_the_filename() {
        assert_eq!(file_label("maps/floor.png", 20), "maps/floor.png");
        assert_eq!(
            file_label("assets/forest/textures/rock.png", 12),
            "…/rock.png"
        );
        assert_eq!(
            file_label("assets/forest/textures/岩石.png", 12),
            "…/岩石.png"
        );
        let label = file_label("assets/Poliigon_RockGrey009_6K.jpg", 20);
        assert!(label.starts_with("Poliigon"));
        assert!(label.ends_with("_6K.jpg"));
        assert!(label.contains('…'));
        assert!(measure_text_width(&label) <= 20);
    }
}
