use anyhow::{Context, Result, ensure};
use indicatif::{HumanBytes, MultiProgress, ProgressBar, ProgressStyle};
use std::{
    cell::Cell,
    io::{self, IsTerminal, Read, Write},
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

static DISPLAY: LazyLock<MultiProgress> = LazyLock::new(MultiProgress::new);

#[derive(Default)]
pub struct TraceWriter(Vec<u8>);

impl Write for TraceWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.0.is_empty() {
            DISPLAY.suspend(|| io::stderr().lock().write_all(&self.0))?;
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

    pub fn start(&self, name: String, raw: u64, size: Option<u64>) -> Download<'_> {
        let bar = ProgressBar::hidden();
        if self.show_bars {
            bar.set_message(name);
        }
        let transfer = Download {
            transfers: self,
            raw,
            bar,
            size: Cell::new(None),
            credited: Cell::new(0),
            started: Instant::now(),
            done: false,
        };
        transfer.start_body(size);
        if self.show_bars {
            DISPLAY.insert_before(&self.total, transfer.bar.clone());
            transfer.bar.tick();
        }
        transfer
    }

    pub fn start_upload<'a>(&self, name: &'a str, cancelled: &'a AtomicBool) -> Upload<'a> {
        Upload::open(name, self.quiet, Some(&self.total), Some(cancelled))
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
            self.total.finish_and_clear();
            DISPLAY.remove(&self.total);
        }
    }
}

pub struct Download<'a> {
    transfers: &'a Transfers,
    raw: u64,
    bar: ProgressBar,
    size: Cell<Option<u64>>,
    credited: Cell<u64>,
    started: Instant,
    done: bool,
}

impl Download<'_> {
    pub fn start_body(&self, size: Option<u64>) {
        // A retried GET starts a fresh response. Remove the previous attempt's progress.
        self.transfers.total.dec(self.credited.replace(0));
        self.size.set(size);
        self.bar.reset();
        if self.transfers.show_bars {
            match size {
                Some(size) => {
                    self.bar.set_length(size);
                    self.bar.set_style(style(
                        "{msg:38!} [{wide_bar:.cyan/dim}] {bytes}/{total_bytes} {bytes_per_sec}",
                    ));
                }
                None => self
                    .bar
                    .set_style(style("{msg:38!} {spinner:.cyan} {bytes} {bytes_per_sec}")),
            }
            self.bar.tick();
        }
    }

    pub fn advance(&self, bytes: u64) {
        self.bar.inc(bytes);
        if let Some(size) = self.size.get().filter(|&size| size != 0) {
            let credited = (u128::from(self.bar.position().min(size)) * u128::from(self.raw)
                / u128::from(size)) as u64;
            self.transfers
                .total
                .inc(credited - self.credited.replace(credited));
        }
    }

    pub fn reader<'a>(&'a self, source: impl Read + 'a) -> impl Read + 'a {
        TrackedReader {
            source,
            transfer: self,
        }
    }

    pub fn finish(mut self) {
        self.done = true;
        let bytes = self.bar.position();
        self.transfers.total.inc(self.raw - self.credited.get());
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

struct TrackedReader<'a, 'batch, R> {
    source: R,
    transfer: &'a Download<'batch>,
}

impl<R: Read> Read for TrackedReader<'_, '_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let limit = buffer.len().min(64 * 1024);
        let count = self.source.read(&mut buffer[..limit])?;
        self.transfer.advance(count as u64);
        Ok(count)
    }
}

impl Drop for Download<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.transfers.total.dec(self.credited.get());
        }
        if self.transfers.show_bars {
            self.bar.finish_and_clear();
            DISPLAY.remove(&self.bar);
        }
    }
}

pub struct Upload<'a> {
    name: &'a str,
    bar: Option<ProgressBar>,
    cancelled: Option<&'a AtomicBool>,
}

impl<'a> Upload<'a> {
    pub fn new(name: &'a str, quiet: bool) -> Self {
        Self::open(name, quiet, None, None)
    }

    fn open(
        name: &'a str,
        quiet: bool,
        before: Option<&ProgressBar>,
        cancelled: Option<&'a AtomicBool>,
    ) -> Self {
        let bar = (!quiet && io::stderr().is_terminal() && !DISPLAY.is_hidden()).then(|| {
            let row = ProgressBar::hidden().with_message(name.to_owned());
            match before {
                Some(total) => DISPLAY.insert_before(total, row),
                None => DISPLAY.add(row),
            }
        });
        let upload = Self {
            name,
            bar,
            cancelled,
        };
        upload.wait("Checking store");
        if let Some(bar) = &upload.bar {
            bar.enable_steady_tick(Duration::from_millis(125));
        }
        upload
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

    pub fn object(&self, object: impl std::fmt::Display) {
        if let Some(bar) = &self.bar {
            bar.set_message(format!("{object}  {}", self.name));
        }
    }

    pub fn wait(&self, phase: &'static str) {
        if let Some(bar) = &self.bar {
            bar.set_style(style("{spinner:.cyan} {prefix} {msg:42!} {elapsed}"));
            bar.set_prefix(phase);
            bar.reset_elapsed();
            bar.tick();
        }
    }

    pub fn body<R: Read>(&self, phase: &'static str, reader: R, size: u64) -> impl Read + use<R> {
        if let Some(bar) = &self.bar {
            bar.reset();
            bar.set_length(size);
            bar.set_prefix(phase);
            bar.set_style(style(
                "{prefix} {msg:34!} [{wide_bar:.cyan/dim}] {bytes}/{total_bytes} {bytes_per_sec}",
            ));
            bar.tick();
        }
        UploadBody {
            reader,
            bar: self.bar.clone(),
        }
    }
}

impl Drop for Upload<'_> {
    fn drop(&mut self) {
        if let Some(bar) = &self.bar {
            bar.disable_steady_tick();
            bar.finish_and_clear();
            DISPLAY.remove(bar);
        }
    }
}

struct UploadBody<R> {
    reader: R,
    bar: Option<ProgressBar>,
}

impl<R: Read> Read for UploadBody<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let limit = buffer.len().min(64 * 1024);
        let count = self.reader.read(&mut buffer[..limit])?;
        if count != 0
            && let Some(bar) = &self.bar
        {
            bar.inc(count as u64);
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
    let span = tracing::debug_span!("download_batch", workers);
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
                    let item = items.lock().expect("download queue lock poisoned").next();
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
        result.context("download batch")
    })
}
