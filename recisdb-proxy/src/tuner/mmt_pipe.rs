//! 合成した MMT/TLV の復号に使う外部フィルタ (stdin → stdout)。
//!
//! 4K/8K の番組情報はこのプロセス内の `crate::mmt_si` が読み、映像と音声は
//! TLV のまま配信するので、TS への変換器は使わない。ここで起動するのは、
//! `[mmttlv] bond_descrambler_command` の復号器だけ。

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use log::{info, warn};

/// Bounded backlog between the tuner read loop and the converter's stdin.
///
/// The read loop must never block on the converter: a stalled child (waiting
/// on a card, say) would otherwise stall the tuner thread and overflow the
/// driver's own buffer. Chunks that do not fit are dropped and counted — a
/// visible gap is better than a wedged tuner.
///
/// The limit is in bytes because chunk sizes vary from a few KB to hundreds of
/// KB. A descrambler may stop reading stdin until the first ECM is answered by the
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

/// How long `Drop` waits, in total, for the converter's I/O threads.
///
/// Killing the child does not close pipes that its own children still hold (a
/// wrapper script, `cmd /c`), and `Drop` runs on the reader's shutdown path,
/// where an endless join would keep the tuner slot occupied.
const WORKER_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
const WORKER_JOIN_POLL: Duration = Duration::from_millis(20);

/// MMT/TLV を受けるチューナーの設定。
///
/// `command_path` は TOML だけで設定する。サーバーがそのまま実行するので、
/// ダッシュボードから書けるようにすると任意コード実行の経路になる。
#[derive(Debug, Clone, Default)]
pub struct MmtTlvConfig {
    /// 合成した搬送波の TLV を復号する TLV → TLV のフィルタ。
    /// `bondriver::bonded::mmt_config_for` が合成ドライバにだけ残す。
    pub tlv_descrambler: Option<TlvFilterCommand>,
    /// この受信の TLV はスクランブルされたままなので、TLV のクライアントに渡さない
    /// (`SharedTuner::delivers_tlv`)。
    pub withhold_raw_tlv: bool,
}

/// An external stdin → stdout filter command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TlvFilterCommand {
    pub command_path: String,
    pub args: Vec<String>,
}

/// Live status of one converter process.
#[derive(Debug, Default)]
pub struct ConverterStatus {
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
        // 認識できない行こそ原因が書いてあるので、そのまま出す。
        warn!("[MmtPipe] descrambler: {}", line);
        *self.last_message.lock().unwrap_or_else(|e| e.into_inner()) = Some(line.to_string());
    }
}

/// A running filter process wired up as a byte-stream transform.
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
    #[cfg(test)]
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

        let deadline = Instant::now() + WORKER_JOIN_TIMEOUT;
        loop {
            let (finished, running): (Vec<_>, Vec<_>) =
                self.workers.drain(..).partition(|w| w.is_finished());
            for worker in finished {
                let _ = worker.join();
            }
            self.workers = running;
            if self.workers.is_empty() {
                break;
            }
            if Instant::now() >= deadline {
                warn!("[MmtPipe] converter I/O thread(s) did not exit within 2s; detaching");
                // Dropping a JoinHandle detaches its thread.
                self.workers.clear();
                break;
            }
            std::thread::sleep(WORKER_JOIN_POLL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The converter exits successfully and writes a full-size TS even when it
    /// anyone gets that the output is ciphertext.
    /// A descrambler may not read stdin until the card answers the first ECM.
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

    /// A wrapper's grandchild keeps stdout/stderr open after the wrapper is
    /// killed, so the reader threads see no EOF. `Drop` must not wait for it.
    #[cfg(unix)]
    #[test]
    fn drop_does_not_wait_for_a_grandchild_holding_the_pipes() {
        let mut pipe = MmtPipe::spawn_with_no_output_timeout(
            "/bin/sh",
            &["-c".to_string(), "(sleep 30) & cat".to_string()],
            NO_OUTPUT_ERROR_AFTER,
        )
        .expect("spawn sh");

        // An echo proves the shell has got past starting the grandchild;
        // killing it earlier would make this test pass for nothing.
        pipe.push(b"ready").expect("push");
        let started = Instant::now();
        while pipe.status().read_bytes() == 0 {
            assert!(started.elapsed() < Duration::from_secs(5), "no echo");
            std::thread::sleep(Duration::from_millis(20));
        }

        let dropping = Instant::now();
        drop(pipe);
        assert!(
            dropping.elapsed() < Duration::from_secs(5),
            "drop took {:?}",
            dropping.elapsed()
        );
    }
}
