//! Parallel folder-to-WebP conversion.
//!
//! One walker streams image paths into a queue; one worker per core decodes, encodes (libwebp,
//! single-threaded per image) and writes. Writes are atomic (temp file + rename), outputs keep the
//! source mtime, and existing outputs are skipped, so an interrupted run resumes where it stopped.
//! Sources that fail to decode are moved to `<input>_errors`; every run writes a text log.

mod decode;
mod encode;

use std::ffi::OsString;
use std::fs;
use std::io::{BufWriter, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Instant, SystemTime};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use decode::Decoded;
use encode::Encoded;
pub use encode::{Encoding, Mode};

/// Lowercase source extensions picked up by the walker. `.webp` sources are never touched.
pub const EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "jfif", "jpe", "bmp", "dib", "gif", "tif", "tiff", "tga", "qoi"];

/// Errors kept for display; the counter keeps counting past this.
const MAX_ERRORS: usize = 10_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Options {
    pub input: PathBuf,
    /// Mirror of the input tree. `None`: in place, each WebP replaces its original.
    pub output: Option<PathBuf>,
    pub encoding: Encoding,
    pub recursive: bool,
    /// Keep the original when the WebP is not smaller (copied into the output folder; untouched in place).
    pub keep_smaller_original: bool,
    /// Replace existing outputs in an output folder. In place never overwrites: `a.png` and `a.jpg`
    /// both map to `a.webp`, and overwriting would delete one of them.
    pub overwrite: bool,
    /// Move sources that fail to decode or encode into [`error_folder`], keeping their subfolders.
    pub move_failed: bool,
    /// Worker threads; 0 = one per logical core.
    pub threads: usize,
}

impl Options {
    pub fn new(input: PathBuf) -> Self {
        let output = default_output(&input);
        Self {
            input,
            output: Some(output),
            encoding: Encoding::default(),
            recursive: true,
            keep_smaller_original: true,
            overwrite: false,
            move_failed: true,
            threads: 0,
        }
    }
}

/// `<input>_webp` next to the input folder.
pub fn default_output(input: &Path) -> PathBuf {
    sibling(input, "_webp")
}

/// `<input>_errors` next to the input folder: on the same volume, so failed files move by rename.
pub fn error_folder(input: &Path) -> PathBuf {
    sibling(input, "_errors")
}

fn sibling(input: &Path, suffix: &str) -> PathBuf {
    let mut name = input.file_name().map(OsString::from).unwrap_or_else(|| OsString::from("images"));
    name.push(suffix);
    input.with_file_name(name)
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileError {
    pub path: String,
    pub error: String,
    /// Where the file was moved ([`Options::move_failed`]).
    pub moved_to: Option<String>,
}

/// Live counters, shared between the workers and whoever reports progress.
#[derive(Default)]
pub struct Progress {
    scanning: AtomicBool,
    found: AtomicU64,
    converted: AtomicU64,
    kept: AtomicU64,
    skipped: AtomicU64,
    failed: AtomicU64,
    moved: AtomicU64,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    errors: Mutex<Vec<FileError>>,
    /// Open while [`run`] runs; every failure is appended, so the log is not capped like `errors`.
    log: Mutex<Option<Log>>,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    /// The walker is still discovering files; `found` will grow.
    pub scanning: bool,
    pub found: u64,
    pub done: u64,
    pub converted: u64,
    /// Original kept: WebP not smaller, animated, >8-bit in lossless mode, over 16383 px, or too
    /// large for lossy VP8 (partition 0 overflow).
    pub kept: u64,
    /// Output already existed.
    pub skipped: u64,
    pub failed: u64,
    /// Failed files moved to the error folder.
    pub moved: u64,
    /// Source bytes of converted files.
    pub bytes_in: u64,
    /// WebP bytes of converted files.
    pub bytes_out: u64,
}

impl Progress {
    pub fn snapshot(&self) -> Snapshot {
        let (converted, kept, skipped, failed) =
            (self.converted.load(Relaxed), self.kept.load(Relaxed), self.skipped.load(Relaxed), self.failed.load(Relaxed));
        Snapshot {
            scanning: self.scanning.load(Relaxed),
            found: self.found.load(Relaxed),
            done: converted + kept + skipped + failed,
            converted,
            kept,
            skipped,
            failed,
            moved: self.moved.load(Relaxed),
            bytes_in: self.bytes_in.load(Relaxed),
            bytes_out: self.bytes_out.load(Relaxed),
        }
    }

    /// Errors recorded after the first `from`, for incremental polling.
    pub fn errors_since(&self, from: usize) -> Vec<FileError> {
        let errors = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        errors.get(from..).map(<[FileError]>::to_vec).unwrap_or_default()
    }

    fn fail(&self, path: &Path, error: String, moved_to: Option<&Path>) {
        self.failed.fetch_add(1, Relaxed);
        if moved_to.is_some() {
            self.moved.fetch_add(1, Relaxed);
        }
        let error = FileError { path: path.display().to_string(), error, moved_to: moved_to.map(|p| p.display().to_string()) };
        if let Some(log) = self.log.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            log.line(format_args!("FAILED {}: {}", error.path, error.error));
            if let Some(dest) = &error.moved_to {
                log.line(format_args!("       moved to {dest}"));
            }
        }
        let mut errors = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        if errors.len() < MAX_ERRORS {
            errors.push(error);
        }
    }
}

/// Text log of one run. The first write error sticks and is returned by [`Log::finish`].
struct Log {
    out: BufWriter<fs::File>,
    error: Option<std::io::Error>,
}

impl Log {
    fn line(&mut self, args: std::fmt::Arguments) {
        if self.error.is_none()
            && let Err(e) = writeln!(self.out, "{args}")
        {
            self.error = Some(e);
        }
    }

    fn finish(mut self) -> std::io::Result<()> {
        match self.error.take() {
            Some(e) => Err(e),
            None => self.out.flush(),
        }
    }
}

enum Outcome {
    Converted { bytes_in: u64, bytes_out: u64 },
    Kept,
    Skipped,
}

enum Failure {
    /// The file's content: decode or encode failed, or the decoder panicked.
    BadFile(String),
    /// Reading or writing failed; the file itself may be fine.
    Io(anyhow::Error),
}

impl From<anyhow::Error> for Failure {
    fn from(e: anyhow::Error) -> Self {
        Failure::Io(e)
    }
}

/// Converts every image under `opts.input`. Returns when all files are done or `cancel` is set;
/// per-file failures land in `progress`, only setup and log errors are returned.
/// Returns the log file: `batchwebp-log-<local time>.txt` in the output folder (in place: the input folder).
pub fn run(opts: &Options, cancel: &AtomicBool, progress: &Progress) -> anyhow::Result<PathBuf> {
    let input = opts.input.as_path();
    if !input.is_dir() {
        bail!("Input is not a folder: {}", input.display());
    }
    if let Some(output) = &opts.output {
        if fs::canonicalize(output).ok().as_deref() == Some(&*fs::canonicalize(input)?) {
            bail!("Output folder is the input folder; choose In place instead");
        }
        fs::create_dir_all(output).with_context(|| format!("Cannot create {}", output.display()))?;
    }
    let threads = match opts.threads {
        0 => std::thread::available_parallelism().map_or(4, |n| n.get()),
        n => n,
    };

    let started = Instant::now();
    let now = chrono::Local::now();
    let log_path = opts.output.as_deref().unwrap_or(input).join(format!("batchwebp-log-{}.txt", now.format("%Y%m%d-%H%M%S")));
    let file = fs::File::create(&log_path).with_context(|| format!("Cannot create {}", log_path.display()))?;
    let mut log = Log { out: BufWriter::new(file), error: None };
    log.line(format_args!("batchWEBP {} log", env!("CARGO_PKG_VERSION")));
    log.line(format_args!("Started:   {}", now.format("%Y-%m-%d %H:%M:%S")));
    log.line(format_args!("Input:     {}", input.display()));
    match &opts.output {
        Some(output) => log.line(format_args!("Output:    {}", output.display())),
        None => log.line(format_args!("Output:    in place")),
    }
    let e = &opts.encoding;
    log.line(format_args!("Encoding:  {:?}, effort {}, near-lossless {}, quality {}", e.mode, e.effort, e.near_lossless, e.quality));
    log.line(format_args!(
        "Options:   subfolders {}, keep smaller original {}, overwrite {}, threads {threads}",
        opts.recursive, opts.keep_smaller_original, opts.overwrite
    ));
    match opts.move_failed {
        true => log.line(format_args!("Failed:    moved to {}", error_folder(input).display())),
        false => log.line(format_args!("Failed:    left in place")),
    }
    log.line(format_args!(""));
    *progress.log.lock().unwrap_or_else(|e| e.into_inner()) = Some(log);

    progress.scanning.store(true, Relaxed);
    // Unbounded: the walk finishes in seconds and gives an accurate total; a path is ~100 bytes.
    let (tx, rx) = crossbeam_channel::unbounded::<PathBuf>();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            walk(opts, cancel, progress, tx);
            progress.scanning.store(false, Relaxed);
        });
        for _ in 0..threads {
            let rx = rx.clone();
            scope.spawn(move || {
                for path in rx {
                    if cancel.load(Relaxed) {
                        break;
                    }
                    match catch_unwind(AssertUnwindSafe(|| convert(&path, opts))) {
                        Ok(Ok(Outcome::Converted { bytes_in, bytes_out })) => {
                            progress.bytes_in.fetch_add(bytes_in, Relaxed);
                            progress.bytes_out.fetch_add(bytes_out, Relaxed);
                            progress.converted.fetch_add(1, Relaxed);
                        }
                        Ok(Ok(Outcome::Kept)) => _ = progress.kept.fetch_add(1, Relaxed),
                        Ok(Ok(Outcome::Skipped)) => _ = progress.skipped.fetch_add(1, Relaxed),
                        Ok(Err(Failure::Io(e))) => progress.fail(&path, format!("{e:#}"), None),
                        Ok(Err(Failure::BadFile(e))) => bad_file(&path, e, opts, progress),
                        Err(panic) => bad_file(&path, format!("decoder panicked: {}", panic_message(&*panic)), opts, progress),
                    }
                }
            });
        }
    });
    progress.scanning.store(false, Relaxed);

    let s = progress.snapshot();
    let mut log = progress.log.lock().unwrap_or_else(|e| e.into_inner()).take().expect("log opened above");
    let saved = if s.bytes_in > 0 { 100.0 * (1.0 - s.bytes_out as f64 / s.bytes_in as f64) } else { 0.0 };
    log.line(format_args!(""));
    log.line(format_args!(
        "{}:  {} after {:.1} s",
        if cancel.load(Relaxed) { "Stopped" } else { "Finished" },
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        started.elapsed().as_secs_f64()
    ));
    log.line(format_args!(
        "Files:     found {}, converted {}, kept {}, skipped {}, failed {} (moved {})",
        s.found, s.converted, s.kept, s.skipped, s.failed, s.moved
    ));
    log.line(format_args!("Size:      {} -> {} bytes ({saved:.1}% saved)", s.bytes_in, s.bytes_out));
    log.finish().with_context(|| format!("Cannot write {}", log_path.display()))?;
    Ok(log_path)
}

/// Records a file whose content failed, moving it to the error folder when asked.
fn bad_file(path: &Path, error: String, opts: &Options, progress: &Progress) {
    if !opts.move_failed {
        return progress.fail(path, error, None);
    }
    match move_to_error_folder(path, opts) {
        Ok(dest) => progress.fail(path, error, Some(&dest)),
        Err(e) => progress.fail(path, format!("{error}; not moved: {e:#}"), None),
    }
}

/// `<input>/a/b.png` -> `<input>_errors/a/b.png`. Never replaces a file already there.
fn move_to_error_folder(src: &Path, opts: &Options) -> anyhow::Result<PathBuf> {
    let rel = src.strip_prefix(&opts.input).unwrap_or(src);
    let dest = error_folder(&opts.input).join(rel);
    if dest.exists() {
        bail!("{} already exists", dest.display());
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).with_context(|| format!("Cannot create {}", parent.display()))?;
    }
    fs::rename(src, &dest).with_context(|| format!("Cannot move to {}", dest.display()))?;
    Ok(dest)
}

fn walk(opts: &Options, cancel: &AtomicBool, progress: &Progress, tx: crossbeam_channel::Sender<PathBuf>) {
    let output = opts.output.clone();
    ignore::WalkBuilder::new(&opts.input)
        .standard_filters(false)
        .follow_links(false)
        .max_depth(if opts.recursive { None } else { Some(1) })
        .threads(2)
        // An output folder inside the input must not feed its own WebPs (or kept copies) back in.
        .filter_entry(move |e| output.as_deref() != Some(e.path()))
        .build_parallel()
        .run(|| {
            let tx = tx.clone();
            Box::new(move |entry| {
                if cancel.load(Relaxed) {
                    return ignore::WalkState::Quit;
                }
                match entry {
                    Ok(e) if e.file_type().is_some_and(|t| t.is_file()) && is_image(e.path()) => {
                        progress.found.fetch_add(1, Relaxed);
                        // Receivers outlive the walker; a send error only means every worker stopped.
                        if tx.send(e.into_path()).is_err() {
                            return ignore::WalkState::Quit;
                        }
                    }
                    Ok(_) => {}
                    Err(err) => progress.fail(&walk_error_path(&err), format!("{err}"), None),
                }
                ignore::WalkState::Continue
            })
        });
}

fn walk_error_path(err: &ignore::Error) -> PathBuf {
    match err {
        ignore::Error::WithPath { path, .. } => path.clone(),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => walk_error_path(err),
        _ => PathBuf::from("<walk>"),
    }
}

pub fn is_image(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

fn convert(src: &Path, opts: &Options) -> Result<Outcome, Failure> {
    let rel = src.strip_prefix(&opts.input).unwrap_or(src);
    let target = match &opts.output {
        Some(out) => out.join(rel).with_extension("webp"),
        None => src.with_extension("webp"),
    };
    let in_place = opts.output.is_none();
    if (in_place || !opts.overwrite) && target.exists() {
        return Ok(Outcome::Skipped);
    }
    // A kept original copied by an earlier run: resuming must not decode and encode it again.
    if let Some(out) = &opts.output
        && !opts.overwrite
        && out.join(rel).exists()
    {
        return Ok(Outcome::Skipped);
    }

    let data = fs::read(src).context("read")?;
    let mtime = fs::metadata(src).and_then(|m| m.modified()).ok();
    let webp = match encode_bytes(&data, &opts.encoding).map_err(|e| Failure::BadFile(format!("{e:#}")))? {
        Some(webp) if !(opts.keep_smaller_original && webp.len() >= data.len()) => Some(webp),
        _ => None,
    };

    let Some(webp) = webp else {
        // The output folder stays a complete mirror: the original goes there unchanged.
        if let Some(out) = &opts.output {
            let dest = out.join(rel);
            if opts.overwrite || !dest.exists() {
                write_atomic(&dest, &data, mtime).context("copy original")?;
            }
        }
        return Ok(Outcome::Kept);
    };

    write_atomic(&target, &webp, mtime).context("write")?;
    if in_place {
        fs::remove_file(src).context("WebP written, but deleting the original failed")?;
    }
    Ok(Outcome::Converted { bytes_in: data.len() as u64, bytes_out: webp.len() as u64 })
}

/// Encoded image file -> WebP bytes. `None`: WebP cannot hold it as asked (animated, over 16383 px,
/// more than 8 bits per channel in lossless mode, lossy partition 0 overflow); keep the original.
pub fn encode_bytes(data: &[u8], encoding: &Encoding) -> anyhow::Result<Option<Vec<u8>>> {
    match decode::decode(data).context("decode")? {
        Decoded::Still(img) => match encode::encode(&img, encoding).map_err(anyhow::Error::msg)? {
            Encoded::Webp(webp) => Ok(Some(webp)),
            Encoded::Keep => Ok(None),
        },
        Decoded::Keep => Ok(None),
    }
}

/// Temp file + rename: a crash never leaves a truncated file under the final name.
fn write_atomic(path: &Path, bytes: &[u8], mtime: Option<SystemTime>) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".batchwebp-tmp");
    let tmp = PathBuf::from(tmp);
    let result = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        if let Some(mtime) = mtime {
            file.set_modified(mtime)?;
        }
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        _ = fs::remove_file(&tmp);
    }
    result
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> &str {
    panic.downcast_ref::<&str>().copied().or_else(|| panic.downcast_ref::<String>().map(String::as_str)).unwrap_or("unknown panic")
}
