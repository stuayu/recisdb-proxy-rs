//! MMT/TLV → MPEG-2 TS conversion stage for 4K tuners.
//!
//! # Why the converter runs here and not as a BonDriver wrapper
//!
//! dantto4k ships `BonDriver_dantto4k.dll`, which loads the real tuner's
//! BonDriver and converts inline — on paper that needs no code here at all.
//! In practice that arrangement was observed to deliver nothing while MMT/TLV
//! was demonstrably flowing, so the raw stream is read by this process (the
//! tuner's own BonDriver is opened normally) and only the *conversion* is
//! delegated, to the `dantto4k` CLI over a pipe:
//!
//! ```text
//! 4K tuner ─BonDriver─▶ SharedTuner reader ─stdin─▶ dantto4k ─stdout─▶ TS ─▶ broadcast
//!                       (raw MMT/TLV bytes)                            (everything
//!                                                                       downstream)
//! ```
//!
//! The conversion sits *before* the broadcast on purpose: one conversion is
//! shared by every subscriber, and the TS analyzer, EPG/logo collectors and
//! all sessions get a stream in the only format they understand.
//!
//! # Descrambling is normally the converter's job
//!
//! We read straight off the tuner's BonDriver, which does not descramble, so
//! the stream reaches `dantto4k` still scrambled and it has to do the ACAS
//! work itself — via a smart card reader (`--smartCardReaderName`) or a
//! CasProxyServer (`--casProxyServer`).
//!
//! `--frontend-descrambled` covers the other case, where something upstream
//! already descrambled and only the remux is wanted. It is exposed as
//! [`MmtConverterConfig::frontend_descrambled`] but off by default, because it
//! does not apply to the plain "raw tuner" path this module exists for.
//!
//! **A failed descramble is silent**: the converter still exits successfully
//! and still writes a full-size TS, just an undecipherable one. That is
//! exactly the "converts fine, plays nothing" symptom, so this module watches
//! stderr and surfaces it instead of quietly publishing ciphertext.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use log::{error, info, warn};

/// Bounded backlog between the tuner read loop and the converter's stdin.
///
/// The read loop must never block on the converter: a stalled child (waiting
/// on a card, say) would otherwise stall the tuner thread and overflow the
/// driver's own buffer. Chunks that do not fit are dropped and counted — a
/// visible gap is better than a wedged tuner.
///
/// The limit is in bytes because chunk sizes vary from a few KB to hundreds of
/// KB. dantto4k stops reading stdin until the first ECM is answered by the
/// card (measured 0.2–0.4 s over BonCasLink, up to its own 10 s timeout); at
/// ~38 Mbit/s a 64-chunk limit of 8 KB reads held only ~0.1 s and shredded the
/// start of every stream. 16 MiB is ~3.5 s at that rate.
const WRITE_BACKLOG_BYTES: u64 = 16 * 1024 * 1024;

/// Channel slots; memory is bounded by [`WRITE_BACKLOG_BYTES`], not this.
const WRITE_BACKLOG_CHUNKS: usize = 4096;

/// Size of each read from the converter's stdout.
const STDOUT_CHUNK: usize = 256 * 1024;
const NO_OUTPUT_ERROR_AFTER: Duration = Duration::from_secs(30);

/// Give up once this many chunks have been dropped without a single byte of
/// converted output coming back.
///
/// At a tuner's ~9 chunks/second this is a few seconds of evidence — long
/// enough that a slow start is not mistaken for a stall, short enough that the
/// operator is not left watching warnings for the whole read timeout.
const STALLED_DROP_LIMIT: u64 = 64;

/// Configuration for the external converter.
///
/// `command_path` is TOML-only for the same reason as `[tsreplace]`: the
/// server executes it directly, so letting the dashboard set it would be a
/// remote code execution vector.
#[derive(Debug, Clone, Default)]
pub struct MmtConverterConfig {
    /// Path to the `dantto4k` executable.
    pub command_path: String,
    /// `--bonCasLinkServer <addr>`: descramble through a BonCasLink server.
    pub boncaslink_server: Option<String>,
    /// `--casProxyServer <addr>`: descramble through a CasProxyServer.
    pub cas_proxy_server: Option<String>,
    /// `--smartCardReaderName <name>`: descramble with a local PC/SC reader.
    pub smart_card_reader_name: Option<String>,
    /// `--frontend-descrambled`: the input is already descrambled, so only
    /// remux MMT/TLV to TS and do not touch a card at all.
    ///
    /// Off by default: reading raw off a tuner's BonDriver means nothing has
    /// descrambled yet. Turning this on when the stream *is* still scrambled
    /// produces a full-size, unplayable TS with no warning at all — worse than
    /// the missing-reader case, which at least says so on stderr.
    pub frontend_descrambled: bool,
    /// The TLV is already descrambled upstream (BonDriverProxyEx B61=1, B25=0).
    /// Suppresses the CAS options and `--frontend-descrambled`, since the
    /// converter (dantto4k v1.0.3 以降) has nothing to descramble.
    pub upstream_descrambled: bool,
    /// Extra arguments appended verbatim, for options this struct does not
    /// model yet (`--disableADTSConversion`, `--customWinscardDLL`, …).
    pub extra_args: Vec<String>,
    /// TLV → TLV descrambler run in front of the converter (stdin → stdout).
    /// Kept only for bonded multi-carrier tunes; see
    /// `bondriver::bonded::converter_config_for`.
    pub tlv_descrambler: Option<TlvFilterCommand>,
    /// The raw TLV this tune produces is still scrambled: convert it, but do
    /// not hand it to raw-TLV clients (`SharedTuner::delivers_tlv`).
    pub withhold_raw_tlv: bool,
}

/// An external stdin → stdout filter command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TlvFilterCommand {
    pub command_path: String,
    pub args: Vec<String>,
}

/// Build the converter's argument list: `-` `-` for stdin → stdout.
///
/// Progress and statistics are suppressed: both go to the console and would
/// otherwise be written for every reader start, drowning the messages that
/// matter.
///
/// Requires a converter that can take a live stdin. Older builds probe the
/// input size with `seekg` (which leaves a non-seekable stream in a failed
/// state) and read in 5MB blocks (which stalls a live feed until that much has
/// accumulated); against one of those this produces no output at all.
pub fn build_args(config: &MmtConverterConfig) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();

    // 上流で復号済み (upstream_descrambled) のときは CAS 系と --frontend-descrambled を出さない。
    if !config.upstream_descrambled {
        if let Some(addr) = config
            .boncaslink_server
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            args.push("--bonCasLinkServer".to_string());
            args.push(addr.to_string());
        }
        if let Some(addr) = config
            .cas_proxy_server
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            args.push("--casProxyServer".to_string());
            args.push(addr.to_string());
        }
        if let Some(name) = config
            .smart_card_reader_name
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            args.push("--smartCardReaderName".to_string());
            args.push(name.to_string());
        }

        if config.frontend_descrambled {
            args.push("--frontend-descrambled".to_string());
        }
    }

    args.push("--no-progress".to_string());
    args.push("--no-stats".to_string());

    args.extend(config.extra_args.iter().cloned());

    // Input and output, in that order, must come last.
    args.push("-".to_string());
    args.push("-".to_string());
    args
}

/// A problem recognised on the converter's stderr.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConverterProblem {
    /// No way to descramble: no reader, or the CasProxyServer is unreachable
    /// and it fell back to local PC/SC.
    ///
    /// The converter keeps going and emits a full-size but still-encrypted TS,
    /// so this has to be reported explicitly or it looks like a tuner fault.
    NoDescrambler,
}

/// Classify one line of converter stderr.
///
/// Matching is substring-based and case-insensitive: the exact wording is not
/// part of any contract, so an unrecognised line is simply passed through to
/// the log rather than treated as fatal.
pub fn classify_stderr_line(line: &str) -> Option<ConverterProblem> {
    let lower = line.to_ascii_lowercase();
    if lower.contains("no smart card readers are available")
        || lower.contains("smart card reader not found")
        || lower.contains("failed to connect to boncaslink server")
        || lower.contains("boncaslink server")
    {
        return Some(ConverterProblem::NoDescrambler);
    }
    None
}

/// Live status of one converter process.
#[derive(Debug, Default)]
pub struct ConverterStatus {
    /// Number of stderr lines that indicated descrambling is not working.
    descramble_errors: AtomicU64,
    /// Chunks dropped because the converter could not keep up.
    dropped_chunks: AtomicU64,
    /// Bytes actually handed to the converter's stdin.
    ///
    /// Separates "the converter never consumed anything" from "it consumed but
    /// produced nothing" — two very different faults that otherwise look
    /// identical from the outside (no TS either way).
    written_bytes: AtomicU64,
    received_bytes: AtomicU64,
    /// Bytes read back from the converter's stdout.
    read_bytes: AtomicU64,
    queued_chunks: AtomicU64,
    /// Bytes waiting for the converter's stdin; bounded by WRITE_BACKLOG_BYTES.
    queued_bytes: AtomicU64,
    input_started_at: Mutex<Option<Instant>>,
    last_output_at: Mutex<Option<Instant>>,
    process_exit_code: std::sync::atomic::AtomicI32,
    /// The most recent unrecognised stderr line, for diagnostics.
    last_message: Mutex<Option<String>>,
}

impl ConverterStatus {
    pub fn descramble_failing(&self) -> bool {
        self.descramble_errors.load(Ordering::Relaxed) > 0
    }

    pub fn descramble_error_count(&self) -> u64 {
        self.descramble_errors.load(Ordering::Relaxed)
    }

    pub fn dropped_chunks(&self) -> u64 {
        self.dropped_chunks.load(Ordering::Relaxed)
    }

    pub fn written_bytes(&self) -> u64 {
        self.written_bytes.load(Ordering::Relaxed)
    }

    pub fn received_bytes(&self) -> u64 {
        self.received_bytes.load(Ordering::Relaxed)
    }

    pub fn process_exit_code(&self) -> Option<i32> {
        match self.process_exit_code.load(Ordering::Relaxed) {
            -2 => None,
            -1 => Some(-1),
            code => Some(code),
        }
    }

    pub fn read_bytes(&self) -> u64 {
        self.read_bytes.load(Ordering::Relaxed)
    }

    pub fn queued_chunks(&self) -> u64 {
        self.queued_chunks.load(Ordering::Relaxed)
    }

    pub fn backlog_capacity() -> u64 {
        WRITE_BACKLOG_CHUNKS as u64
    }

    pub fn queued_bytes(&self) -> u64 {
        self.queued_bytes.load(Ordering::Relaxed)
    }

    pub fn backlog_capacity_bytes() -> u64 {
        WRITE_BACKLOG_BYTES
    }

    pub fn no_output_for(&self) -> Option<Duration> {
        let started = *self
            .input_started_at
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let output = *self
            .last_output_at
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        started.filter(|_| output.is_none()).map(|t| t.elapsed())
    }

    pub fn last_message(&self) -> Option<String> {
        self.last_message
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn record_line(&self, line: &str) {
        match classify_stderr_line(line) {
            Some(ConverterProblem::NoDescrambler) => {
                let n = self.descramble_errors.fetch_add(1, Ordering::Relaxed) + 1;
                // Loud once, then rate-limited: the converter repeats this per
                // ECM and would otherwise bury everything else.
                if n == 1 || n % 100 == 0 {
                    error!(
                        "[MmtPipe] 4K descrambling is not working ({}回目): {}. \
                         出力TSは復号されていない。カードサーバーの起動と \
                         --smartCardReaderName / --casProxyServer / --bonCasLinkServer の設定を確認",
                        n, line
                    );
                }
            }
            None => {
                // 認識できない行こそ原因が書いてある。溜めるだけでは見えないので
                // 出す。変換器は毎秒何かを吐くわけではないので、そのまま流して
                // 問題ない (進捗表示は --no-progress で止めてある)。
                warn!("[MmtPipe] converter: {}", line);
                *self.last_message.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(line.to_string());
            }
        }
    }
}

/// A running `dantto4k` process wired up as a byte-stream transform.
///
/// Shaped like [`crate::tuner::b25_pipe::B25Pipe`] on purpose — `push` takes
/// whatever the driver handed over and returns whatever conversion has
/// produced so far — so the reader loop treats both stages the same way.
pub struct MmtPipe {
    child: Child,
    /// Raw MMT/TLV to the converter. Bounded; see [`WRITE_BACKLOG_CHUNKS`].
    to_child: Option<std::sync::mpsc::SyncSender<Vec<u8>>>,
    /// Converted TS from the converter.
    from_child: std::sync::mpsc::Receiver<Vec<u8>>,
    status: Arc<ConverterStatus>,
    workers: Vec<std::thread::JoinHandle<()>>,
    no_output_error_after: Duration,
}

impl MmtPipe {
    /// Spawn the converter.
    pub fn new(config: &MmtConverterConfig) -> std::io::Result<Self> {
        Self::new_with_first_data_grace(config, NO_OUTPUT_ERROR_AFTER)
    }

    /// Spawn the converter and use the reader's first-TS grace for the
    /// converter's no-output failure boundary.  A slow converter must not be
    /// killed by an older, shorter watchdog while the reader is still in its
    /// explicit startup state.
    pub fn new_with_first_data_grace(
        config: &MmtConverterConfig,
        first_data_grace: Duration,
    ) -> std::io::Result<Self> {
        if config.command_path.trim().is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "MMT/TLV converter path is not configured ([mmttlv] command_path)",
            ));
        }

        Self::spawn_with_no_output_timeout(
            &config.command_path,
            &build_args(config),
            if first_data_grace.is_zero() {
                NO_OUTPUT_ERROR_AFTER
            } else {
                first_data_grace
            },
        )
    }

    /// Spawn an arbitrary stdin → stdout filter (the bonded-TLV descrambler)
    /// with the same plumbing, backlog bound and no-output watchdog.
    pub fn spawn_filter(
        filter: &TlvFilterCommand,
        first_data_grace: Duration,
    ) -> std::io::Result<Self> {
        if filter.command_path.trim().is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "TLV descrambler path is empty ([mmttlv] bond_descrambler_command)",
            ));
        }
        Self::spawn_with_no_output_timeout(
            &filter.command_path,
            &filter.args,
            if first_data_grace.is_zero() {
                NO_OUTPUT_ERROR_AFTER
            } else {
                first_data_grace
            },
        )
    }

    /// Spawn `command_path` with an explicit argument list.
    ///
    /// Split out from [`Self::new`] so the process plumbing can be exercised
    /// against a stand-in command whose options differ from the converter's.
    fn spawn(command_path: &str, args: &[String]) -> std::io::Result<Self> {
        Self::spawn_with_no_output_timeout(command_path, args, NO_OUTPUT_ERROR_AFTER)
    }

    fn spawn_with_no_output_timeout(
        command_path: &str,
        args: &[String],
        no_output_error_after: Duration,
    ) -> std::io::Result<Self> {
        info!(
            "[MmtPipe] Starting converter: {} {}",
            command_path,
            args.join(" ")
        );

        let mut child = Command::new(command_path)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        let mut stdin = child.stdin.take().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "converter stdin unavailable",
            )
        })?;
        let mut stdout = child.stdout.take().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "converter stdout unavailable",
            )
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "converter stderr unavailable",
            )
        })?;

        let status = Arc::new(ConverterStatus::default());
        // AtomicI32::default() is zero, but zero is a valid successful exit
        // code. Keep the running state distinct from exit(0).
        status.process_exit_code.store(-2, Ordering::Relaxed);
        let (to_child, write_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(WRITE_BACKLOG_CHUNKS);
        let (read_tx, from_child) = std::sync::mpsc::channel::<Vec<u8>>();

        let mut workers = Vec::with_capacity(3);

        // stdin feeder.
        let status_for_stdin = Arc::clone(&status);
        workers.push(std::thread::spawn(move || {
            while let Ok(chunk) = write_rx.recv() {
                let len = chunk.len() as u64;
                if let Err(e) = stdin.write_all(&chunk) {
                    warn!("[MmtPipe] Converter stdin write failed: {}", e);
                    break;
                }
                // Counted only after the write returns: a converter that never
                // drains stdin leaves this at zero while the backlog overflows,
                // which is exactly the signature we need to see.
                status_for_stdin
                    .queued_chunks
                    .fetch_sub(1, Ordering::Relaxed);
                status_for_stdin
                    .queued_bytes
                    .fetch_sub(len, Ordering::Relaxed);
                status_for_stdin
                    .written_bytes
                    .fetch_add(len, Ordering::Relaxed);
            }
            // Closing stdin lets the converter flush and exit.
            drop(stdin);
        }));

        // stdout collector.
        let status_for_stdout = Arc::clone(&status);
        workers.push(std::thread::spawn(move || {
            let mut buf = vec![0u8; STDOUT_CHUNK];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        status_for_stdout
                            .read_bytes
                            .fetch_add(n as u64, Ordering::Relaxed);
                        *status_for_stdout
                            .last_output_at
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
                        if read_tx.send(buf[..n].to_vec()).is_err() {
                            break; // pipe dropped
                        }
                    }
                    Err(e) => {
                        warn!("[MmtPipe] Converter stdout read failed: {}", e);
                        break;
                    }
                }
            }
        }));

        // stderr watcher — this is what turns a silent descramble failure into
        // something an operator can see.
        let status_for_stderr = Arc::clone(&status);
        workers.push(std::thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines() {
                match line {
                    Ok(line) => {
                        let line = line.trim();
                        if !line.is_empty() {
                            status_for_stderr.record_line(line);
                        }
                    }
                    Err(_) => break,
                }
            }
        }));

        Ok(Self {
            child,
            to_child: Some(to_child),
            from_child,
            status,
            workers,
            no_output_error_after,
        })
    }

    pub fn status(&self) -> &Arc<ConverterStatus> {
        &self.status
    }

    pub fn refresh_process_status(&mut self) {
        if let Ok(Some(exit)) = self.child.try_wait() {
            self.status
                .process_exit_code
                .store(exit.code().unwrap_or(-1), Ordering::Relaxed);
        }
    }

    /// Feed raw MMT/TLV and collect whatever TS is ready.
    ///
    /// Never blocks on the converter. The returned buffer is empty whenever
    /// conversion has not produced anything yet, which is normal at start-up.
    pub fn push(&mut self, input: &[u8]) -> std::io::Result<Vec<u8>> {
        if !input.is_empty() {
            let Some(tx) = self.to_child.as_ref() else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "converter input already closed",
                ));
            };
            let queued = self.status.queued_bytes.load(Ordering::Relaxed);
            // Always admit a chunk into an empty backlog so one oversized
            // read can never be dropped forever.
            let over_budget = queued > 0 && queued + input.len() as u64 > WRITE_BACKLOG_BYTES;
            let sent = if over_budget {
                Err(std::sync::mpsc::TrySendError::Full(Vec::new()))
            } else {
                // Count before sending: the feeder subtracts as soon as it
                // has written, which may happen before try_send returns.
                self.status
                    .queued_bytes
                    .fetch_add(input.len() as u64, Ordering::Relaxed);
                self.status.queued_chunks.fetch_add(1, Ordering::Relaxed);
                let result = tx.try_send(input.to_vec());
                if result.is_err() {
                    self.status
                        .queued_bytes
                        .fetch_sub(input.len() as u64, Ordering::Relaxed);
                    self.status.queued_chunks.fetch_sub(1, Ordering::Relaxed);
                }
                result
            };
            match sent {
                Ok(()) => {
                    self.status
                        .received_bytes
                        .fetch_add(input.len() as u64, Ordering::Relaxed);
                    let mut started = self
                        .status
                        .input_started_at
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if started.is_none() {
                        *started = Some(Instant::now());
                    }
                }
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    let n = self.status.dropped_chunks.fetch_add(1, Ordering::Relaxed) + 1;
                    if n == 1 || n % 100 == 0 {
                        // A full backlog means we never attempt a write, and a
                        // write is the only thing that would surface a dead
                        // child as a broken pipe — so a converter that exited
                        // immediately looks exactly like one that is merely
                        // slow. Check explicitly rather than inferring.
                        let exited = match self.child.try_wait() {
                            Ok(Some(status)) => Some(status.to_string()),
                            Ok(None) => None,
                            Err(e) => Some(format!("unknown ({e})")),
                        };

                        // The byte counters are the rest of the diagnosis: 0
                        // written means the converter is not reading its stdin
                        // at all, which is a different fault from "reading but
                        // producing nothing".
                        warn!(
                            "[MmtPipe] Converter cannot keep up; dropped {} chunk(s) of MMT/TLV \
                             (written to converter: {} bytes, received: {} bytes, process: {})",
                            n,
                            self.status.written_bytes(),
                            self.status.read_bytes(),
                            match &exited {
                                Some(status) => format!("EXITED {status}"),
                                None => "running".to_string(),
                            }
                        );

                        if let Some(status) = exited {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::BrokenPipe,
                                format!(
                                    "MMT/TLV converter exited ({status}) after accepting {} bytes. \
                                     Check the converter's own output above for the reason",
                                    self.status.written_bytes()
                                ),
                            ));
                        }
                    }

                    // Dropping MMT/TLV is not a recoverable degradation the way
                    // dropping TS frames is — the stream is being shredded and
                    // nothing downstream will ever parse it. Once the backlog
                    // has overflowed this much with *nothing* coming back, the
                    // converter is not going to start working; fail loudly
                    // instead of warning for the rest of the read timeout.
                    //
                    // The test is on bytes *received*, not bytes written: the
                    // OS pipe buffer absorbs the first tens of KB even when the
                    // converter never reads its stdin, so `written_bytes` is a
                    // poor stall signal. It is still reported, because it
                    // separates "never consumed anything" from "consumed but
                    // produced nothing".
                    if n >= STALLED_DROP_LIMIT && self.status.read_bytes() == 0 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            format!(
                                "MMT/TLV converter produced no output at all after {} dropped \
                                 chunk(s) ({} bytes accepted on stdin). It is running but not \
                                 converting: check that it supports '-' (stdin/stdout) pipe mode \
                                 on this platform, and that it is not blocked waiting on the CAS \
                                 proxy or a smart card",
                                n,
                                self.status.written_bytes()
                            ),
                        ));
                    }
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    // The feeder thread only ends when a write to the child
                    // failed, which means the child is gone. Report why rather
                    // than naming our own internal thread — the exit status is
                    // the useful half.
                    let status = match self.child.try_wait() {
                        Ok(Some(status)) => status.to_string(),
                        Ok(None) => "still running (stdin closed unexpectedly)".to_string(),
                        Err(e) => format!("unknown ({e})"),
                    };
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        format!(
                            "MMT/TLV converter exited ({status}) after accepting {} bytes. \
                             Check the converter's own output above for the reason",
                            self.status.written_bytes()
                        ),
                    ));
                }
            }
        }

        let mut out = Vec::new();
        while let Ok(chunk) = self.from_child.try_recv() {
            out.extend_from_slice(&chunk);
        }
        if out.is_empty()
            && self
                .status
                .no_output_for()
                .is_some_and(|d| d >= self.no_output_error_after)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "MMT/TLV converter produced no stdout for {}s",
                    self.no_output_error_after.as_secs()
                ),
            ));
        }
        Ok(out)
    }
}

impl Drop for MmtPipe {
    fn drop(&mut self) {
        // Dropping the sender closes stdin, which is how the converter is
        // asked to finish; kill covers the case where it does not.
        self.to_child = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_put_the_pipe_placeholders_last() {
        let args = build_args(&MmtConverterConfig {
            command_path: "dantto4k".to_string(),
            ..Default::default()
        });
        // `input output` are positional and must stay at the end.
        assert_eq!(&args[args.len() - 2..], &["-".to_string(), "-".to_string()]);
        assert!(args.contains(&"--no-progress".to_string()));
        assert!(args.contains(&"--no-stats".to_string()));
    }

    #[test]
    fn cas_options_are_passed_through() {
        let args = build_args(&MmtConverterConfig {
            command_path: "dantto4k".to_string(),
            cas_proxy_server: Some("127.0.0.1:24000".to_string()),
            smart_card_reader_name: Some("My Reader 0".to_string()),
            extra_args: vec!["--disableADTSConversion".to_string()],
            ..Default::default()
        });

        let pos = |flag: &str| args.iter().position(|a| a == flag).expect(flag);
        assert_eq!(args[pos("--casProxyServer") + 1], "127.0.0.1:24000");
        assert_eq!(args[pos("--smartCardReaderName") + 1], "My Reader 0");
        assert!(args.contains(&"--disableADTSConversion".to_string()));
        assert_eq!(&args[args.len() - 2..], &["-".to_string(), "-".to_string()]);
    }

    #[test]
    fn boncaslink_option_is_passed_through() {
        let args = build_args(&MmtConverterConfig {
            command_path: "dantto4k".to_string(),
            boncaslink_server: Some("  192.168.1.10:6900  ".to_string()),
            ..Default::default()
        });
        let pos = args.iter().position(|a| a == "--bonCasLinkServer").unwrap();
        assert_eq!(args[pos + 1], "192.168.1.10:6900");
    }

    #[test]
    fn frontend_descrambled_is_opt_in() {
        let default_args = build_args(&MmtConverterConfig {
            command_path: "dantto4k".to_string(),
            ..Default::default()
        });
        assert!(
            !default_args.contains(&"--frontend-descrambled".to_string()),
            "reading raw off a tuner means nothing has descrambled yet"
        );

        let args = build_args(&MmtConverterConfig {
            command_path: "dantto4k".to_string(),
            frontend_descrambled: true,
            ..Default::default()
        });
        assert!(args.contains(&"--frontend-descrambled".to_string()));
        assert_eq!(&args[args.len() - 2..], &["-".to_string(), "-".to_string()]);
    }

    #[test]
    fn blank_cas_settings_are_omitted_rather_than_passed_empty() {
        // An empty string in the config file must not become `--casProxyServer ""`,
        // which the converter would reject.
        let args = build_args(&MmtConverterConfig {
            command_path: "dantto4k".to_string(),
            cas_proxy_server: Some("   ".to_string()),
            smart_card_reader_name: Some(String::new()),
            ..Default::default()
        });
        assert!(!args.contains(&"--casProxyServer".to_string()));
        assert!(!args.contains(&"--smartCardReaderName".to_string()));
        let args = build_args(&MmtConverterConfig {
            boncaslink_server: Some(" ".into()),
            ..Default::default()
        });
        assert!(!args.contains(&"--bonCasLinkServer".to_string()));
    }

    #[test]
    fn upstream_descrambled_omits_cas_and_frontend_flags() {
        let args = build_args(&MmtConverterConfig {
            command_path: "dantto4k".to_string(),
            boncaslink_server: Some("192.168.1.10:6900".to_string()),
            cas_proxy_server: Some("127.0.0.1:24000".to_string()),
            smart_card_reader_name: Some("My Reader 0".to_string()),
            frontend_descrambled: true,
            upstream_descrambled: true,
            ..Default::default()
        });
        assert_eq!(
            args,
            vec![
                "--no-progress".to_string(),
                "--no-stats".to_string(),
                "-".to_string(),
                "-".to_string(),
            ]
        );
    }

    #[test]
    fn upstream_descrambled_keeps_extra_args_before_io() {
        let args = build_args(&MmtConverterConfig {
            command_path: "dantto4k".to_string(),
            upstream_descrambled: true,
            extra_args: vec!["--disableADTSConversion".to_string()],
            ..Default::default()
        });
        assert_eq!(
            args,
            vec![
                "--no-progress".to_string(),
                "--no-stats".to_string(),
                "--disableADTSConversion".to_string(),
                "-".to_string(),
                "-".to_string(),
            ]
        );
    }

    /// The converter exits successfully and writes a full-size TS even when it
    /// could not descramble a single packet, so this line is the only warning
    /// anyone gets that the output is ciphertext.
    #[test]
    fn stderr_reports_a_missing_descrambler() {
        assert_eq!(
            classify_stderr_line("No smart card readers are available"),
            Some(ConverterProblem::NoDescrambler)
        );
        // Case and surrounding text must not matter.
        assert_eq!(
            classify_stderr_line("  ERROR: no smart card readers are available  "),
            Some(ConverterProblem::NoDescrambler)
        );
        assert_eq!(
            classify_stderr_line("Failed to connect to BonCasLink server"),
            Some(ConverterProblem::NoDescrambler)
        );
        assert_eq!(
            classify_stderr_line("BonCasLink server communication failed"),
            Some(ConverterProblem::NoDescrambler)
        );
        // Anything else is just logged.
        assert_eq!(classify_stderr_line("[50.0%] 100/200 MiB"), None);
        assert_eq!(classify_stderr_line(""), None);
    }

    #[test]
    fn status_counts_and_latches_descramble_failures() {
        let status = ConverterStatus::default();
        assert!(!status.descramble_failing());

        status.record_line("No smart card readers are available");
        status.record_line("No smart card readers are available");
        assert!(status.descramble_failing());
        assert_eq!(status.descramble_error_count(), 2);

        // Unrecognised lines are kept for diagnostics but are not failures.
        status.record_line("TLV: NullPacket: 578067");
        assert_eq!(status.descramble_error_count(), 2);
        assert_eq!(
            status.last_message().as_deref(),
            Some("TLV: NullPacket: 578067")
        );
    }

    #[test]
    fn a_missing_converter_path_is_rejected_before_spawning() {
        let err = match MmtPipe::new(&MmtConverterConfig::default()) {
            Err(e) => e,
            Ok(_) => panic!("an unconfigured converter path must not spawn anything"),
        };
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    /// dantto4k does not read stdin until the card answers the first ECM.
    /// Several MB of small reads arriving meanwhile must be held, not dropped.
    #[cfg(unix)]
    #[test]
    fn a_converter_that_pauses_at_start_loses_nothing() {
        let mut pipe = MmtPipe::spawn(
            "/bin/sh",
            &["-c".to_string(), "sleep 0.5; cat >/dev/null".to_string()],
        )
        .expect("spawn sh");

        // ~4 MB in 8 KB reads, faster than the converter starts.
        let chunk = vec![0u8; 8 * 1024];
        for _ in 0..512 {
            pipe.push(&chunk)
                .expect("push must not fail during a short pause");
        }
        assert_eq!(pipe.status().dropped_chunks(), 0);
        assert!(pipe.status().queued_bytes() <= ConverterStatus::backlog_capacity_bytes());
    }

    /// A converter that produces nothing must be reported, not warned about
    /// forever: dropping MMT/TLV shreds the stream, so there is nothing to
    /// recover by continuing. Observed for real — the process stayed alive and
    /// the backlog overflowed for minutes while no TS ever came back.
    #[cfg(unix)]
    #[test]
    fn a_converter_that_never_reads_stdin_is_reported() {
        // `sleep` ignores stdin entirely, which is exactly the failure mode.
        let mut pipe = MmtPipe::spawn("/bin/sleep", &["30".to_string()]).expect("spawn sleep");

        // Push until the bounded backlog fills and the stall limit trips.
        let chunk = vec![0u8; 64 * 1024];
        let mut err = None;
        for _ in 0..(WRITE_BACKLOG_BYTES / chunk.len() as u64 + STALLED_DROP_LIMIT + 8) {
            if let Err(e) = pipe.push(&chunk) {
                err = Some(e);
                break;
            }
        }

        let err = err.expect("a converter that produces nothing must eventually be reported");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        assert!(
            err.to_string().contains("no output at all"),
            "the message must name the actual fault: {err}"
        );
        assert_eq!(pipe.status().read_bytes(), 0);
    }

    /// A converter that exits immediately must be reported as such. While the
    /// backlog is full nothing is ever written, and a write is the only thing
    /// that would surface a dead child as a broken pipe — so without an
    /// explicit check this is indistinguishable from a slow converter.
    #[cfg(unix)]
    #[test]
    fn a_converter_that_exits_immediately_is_reported() {
        let mut pipe =
            MmtPipe::spawn("/bin/sh", &["-c".to_string(), "exit 3".to_string()]).expect("spawn sh");

        // Give it a moment to actually exit before pushing.
        std::thread::sleep(std::time::Duration::from_millis(200));

        let chunk = vec![0u8; 64 * 1024];
        let mut err = None;
        for _ in 0..(WRITE_BACKLOG_BYTES / chunk.len() as u64 + STALLED_DROP_LIMIT + 8) {
            if let Err(e) = pipe.push(&chunk) {
                err = Some(e);
                break;
            }
        }

        let err = err.expect("a converter that exited must be reported");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        let message = err.to_string();
        assert!(
            message.contains("converter exited"),
            "the message must name the converter, not an internal thread: {message}"
        );
        assert!(
            message.contains("exit status: 3") || message.contains("exit code: 3"),
            "the exit status is the useful half: {message}"
        );
    }

    /// The bonded-TLV descrambler is any stdin → stdout filter; it gets its
    /// arguments verbatim (none of the converter's `-` `-` / `--no-progress`).
    #[cfg(unix)]
    #[test]
    fn spawn_filter_passes_bytes_through_a_plain_filter() {
        let filter = TlvFilterCommand {
            command_path: "/bin/cat".into(),
            args: vec![],
        };
        let mut pipe = MmtPipe::spawn_filter(&filter, Duration::ZERO).expect("spawn cat");
        let payload: Vec<u8> = (0..4096u32).map(|i| i as u8).collect();
        let mut out = pipe.push(&payload).expect("push");
        for _ in 0..50 {
            if out.len() >= payload.len() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            out.extend(pipe.push(&[]).expect("drain"));
        }
        assert_eq!(out, payload);
        let empty = TlvFilterCommand::default();
        assert!(MmtPipe::spawn_filter(&empty, Duration::ZERO).is_err());
    }

    /// The byte counters are what separate "never consumed anything" from
    /// "consumed but produced nothing".
    #[cfg(unix)]
    #[test]
    fn byte_counters_track_both_directions() {
        let mut pipe = MmtPipe::spawn("/bin/cat", &["-".to_string()]).expect("spawn cat");
        let payload = vec![0x7Fu8; 2048];
        pipe.push(&payload).expect("push");

        let mut received = 0usize;
        for _ in 0..50 {
            if received >= payload.len() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            received += pipe.push(&[]).expect("drain").len();
        }

        assert_eq!(pipe.status().written_bytes(), payload.len() as u64);
        assert_eq!(pipe.status().read_bytes(), payload.len() as u64);
        assert_eq!(pipe.status().dropped_chunks(), 0);
    }

    /// End-to-end through a real child process: `cat` stands in for the
    /// converter, so this exercises the spawn / feed / collect plumbing
    /// without needing dantto4k or a 4K tuner.
    #[cfg(unix)]
    #[test]
    fn bytes_survive_a_round_trip_through_the_child() {
        // `cat -` reads stdin and writes stdout, which is the same contract
        // the converter is driven under. Its own option set differs, so this
        // goes through `spawn` rather than `build_args`.
        let mut pipe = MmtPipe::spawn("/bin/cat", &["-".to_string()]).expect("spawn cat");

        let payload = vec![0x7Fu8; 4096];
        pipe.push(&payload).expect("push");

        // The child echoes asynchronously; give it a moment and drain.
        let mut received = Vec::new();
        for _ in 0..50 {
            if received.len() >= payload.len() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            received.extend(pipe.push(&[]).expect("drain"));
        }

        assert_eq!(received.len(), payload.len(), "all bytes must come back");
        assert_eq!(received, payload);
        assert!(!pipe.status().descramble_failing());
    }
}
