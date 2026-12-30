//! `GET /mirakurun/api/programs/:id/stream` gating (STREAMING_DESIGN.md §7.1,
//! `docs/EPGSTATION_COMPAT.md` §3/§5).
//!
//! EPGStation's EPG-reservation recording resolves a `reserve` to a program
//! id, then opens this endpoint expecting the body to start emitting bytes
//! only once the target event has actually become EIT[p/f] "present" (not at
//! `reserve.startAt` — programs slip). Real Mirakurun implements this by
//! watching its own live EIT[p/f] cache; this project has no such
//! process-wide cache (`tuner/epg_collector.rs` only *writes* to the
//! `programs` table, it does not expose "what is present right now"), so
//! this module reassembles EIT[p/f] sections itself, directly off the same
//! TS chunks the HTTP body would otherwise pass straight through.
//!
//! Two pieces, deliberately separated so the state machine is unit-testable
//! without any TS/broadcast plumbing:
//! - [`ProgramGate`]: pure state machine — "has the target event become
//!   present yet, and has it since stopped being present".
//! - [`gated_program_stream`]: wires a [`ProgramGate`] to a live
//!   [`BodyReceiver`] (a local tuner or a lease on a peer's tuner),
//!   parsing EIT out of each chunk with a
//!   purpose-built lightweight [`EitPfCollector`] (same TS/PSI reassembly
//!   pattern as `tuner/epg_collector.rs::EpgCollector`, but keeping only the
//!   present/following table_id, and reporting straight to the gate instead
//!   of the DB).

use std::time::Duration;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::stream::{self, Stream};
use log::{debug, warn};
use tokio::sync::{broadcast, mpsc};

use crate::ts_analyzer::service_filter::TsServiceFilter;
use crate::ts_analyzer::{
    table_id, EitTable, PsiSection, SectionCollector, TsPacket, TS_PACKET_SIZE,
};
use crate::web::stream::{BodyReceiver, StreamCleanup, TsAligner};
use crate::web::tlv_align::TlvAligner;

/// How long past `programs.start_at + duration_secs` this gate keeps waiting
/// for the target event to become present before giving up. Programs
/// occasionally get bumped/cancelled after being scheduled (breaking news,
/// sports overrun elsewhere in the day, ...) and would then never post an
/// EIT[p/f] with this `event_id` as present; without a cutoff a client that
/// opens this endpoint for a program that never airs would pin a tuner
/// forever. One hour is a generous margin past the program's own scheduled
/// end — comfortably longer than any realistic slip while still bounded.
pub(crate) const PRESENT_WAIT_GRACE: Duration = Duration::from_secs(60 * 60);

/// Converts an absolute `DateTime<Utc>` deadline into a `tokio::time::Instant`
/// so it can be raced against `rx.recv()`/`shutdown_rx.recv()` in a
/// `tokio::select!` (see [`gated_program_stream`]) without waiting for a TS
/// chunk to arrive first — a completely silent multiplex would otherwise
/// never trip [`PRESENT_WAIT_GRACE`]. An already-elapsed deadline maps to
/// "now", so the branch fires on the very next poll instead of blocking.
fn deadline_to_instant(deadline: DateTime<Utc>) -> tokio::time::Instant {
    let remaining = (deadline - Utc::now()).to_std().unwrap_or(Duration::ZERO);
    tokio::time::Instant::now() + remaining
}

// ============================================================================
// ProgramGate: pure state machine
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateState {
    /// Target event has not yet been observed as EIT[p/f] present.
    Waiting,
    /// Target event is (or was, as of the last observation) present.
    Streaming,
    /// A *different* event has since become present on the target service —
    /// the target program's broadcast has ended.
    Ended,
}

/// Pure EIT[p/f]-driven state machine deciding whether the body stream
/// should currently be emitting bytes. Holds no TS/broadcast state — see
/// module doc comment.
pub(crate) struct ProgramGate {
    target_sid: u16,
    target_event_id: u16,
    state: GateState,
}

impl ProgramGate {
    pub(crate) fn new(target_sid: u16, target_event_id: u16) -> Self {
        Self {
            target_sid,
            target_event_id,
            state: GateState::Waiting,
        }
    }

    pub(crate) fn is_streaming(&self) -> bool {
        self.state == GateState::Streaming
    }

    pub(crate) fn is_ended(&self) -> bool {
        self.state == GateState::Ended
    }

    /// Feed one already-parsed EIT p/f actual section (table_id == 0x4E).
    /// `first_event_id` is the `event_id` of the section's present event
    /// (`section_number == 0`); `section_number == 1` (following) sections
    /// carry no "is this present right now" information and are ignored.
    ///
    /// Callers are expected to have already filtered out anything that isn't
    /// `table_id == EIT_PF_ACTUAL` (0x4E) — 0x4F (other TS) and the
    /// 0x50-0x6F schedule range say nothing about what is present *right
    /// now* on *this* service and must never reach this method.
    pub(crate) fn observe_eit_pf_actual(
        &mut self,
        section_number: u8,
        service_id: u16,
        event_id: u16,
    ) {
        if self.state == GateState::Ended {
            return;
        }
        if section_number != 0 {
            // "following" section: no present-event information.
            return;
        }
        if service_id != self.target_sid {
            // Present/following on some other service on the same
            // multiplex — irrelevant to this program.
            return;
        }

        match self.state {
            GateState::Waiting => {
                if event_id == self.target_event_id {
                    self.state = GateState::Streaming;
                }
                // else: some other event is present right now; keep waiting
                // — the target event has not started yet.
            }
            GateState::Streaming => {
                if event_id != self.target_event_id {
                    self.state = GateState::Ended;
                }
            }
            GateState::Ended => unreachable!("handled above"),
        }
    }
}

// ============================================================================
// EitPfCollector: TS -> EIT p/f actual sections, feeding a ProgramGate
// ============================================================================

/// Lightweight EIT collector scoped to this gate's needs only: PID 0x0012,
/// `table_id == EIT_PF_ACTUAL` (0x4E) sections, forwarded straight into a
/// [`ProgramGate`]. Deliberately not `tuner/epg_collector.rs::EpgCollector`
/// reused — that collector's job is persisting *all* EIT (p/f *and*
/// schedule, actual *and* other) into the `programs` table; this one only
/// needs the narrow "what is present right now on this one service" signal,
/// and keeping it separate avoids coupling this request-scoped gate to the
/// process-wide `EPG_SENDER` channel `EpgCollector` writes through.
struct EitPfCollector {
    collector: SectionCollector,
}

impl EitPfCollector {
    fn new() -> Self {
        Self {
            collector: SectionCollector::new(),
        }
    }

    /// Feed a raw TS chunk, reporting every EIT p/f actual (0x4E) section's
    /// (section_number, service_id, first event_id) into `gate`. Same
    /// best-effort parsing conventions as `EpgCollector::process_ts_chunk`:
    /// malformed packets/sections are silently skipped, never panics on
    /// garbage input.
    fn process_ts_chunk(&mut self, data: &[u8], gate: &mut ProgramGate) {
        let mut offset = 0usize;
        while offset + TS_PACKET_SIZE <= data.len() {
            if data[offset] != 0x47 {
                offset += 1;
                continue;
            }
            if let Ok(packet) = TsPacket::parse(&data[offset..offset + TS_PACKET_SIZE]) {
                if packet.header.pid == crate::ts_analyzer::pid::EIT
                    && !packet.header.transport_error
                    && !packet.header.is_scrambled()
                    && packet.header.has_payload()
                {
                    let sections = self.collector.add_data(
                        packet.payload,
                        packet.header.continuity_counter,
                        packet.header.payload_unit_start,
                    );
                    for section_data in &sections {
                        self.process_section(section_data, gate);
                    }
                }
            }
            offset += TS_PACKET_SIZE;
        }
    }

    fn process_section(&mut self, section_data: &[u8], gate: &mut ProgramGate) {
        let Ok(section) = PsiSection::parse(section_data) else {
            return;
        };
        // Only present/following, actual TS — see `ProgramGate::observe_eit_pf_actual`
        // doc comment on why 0x4F/schedule must never reach the gate.
        if section.header.table_id != table_id::EIT_PF_ACTUAL {
            return;
        }
        let Ok(eit) = EitTable::parse(&section) else {
            return;
        };
        let Some(first_event) = eit.events.first() else {
            return;
        };
        gate.observe_eit_pf_actual(eit.section_number, eit.service_id, first_event.event_id);
    }
}

// ============================================================================
// gated_program_stream
// ============================================================================

struct GatedStreamState {
    rx: BodyReceiver,
    /// Fires when the dashboard asks this client to disconnect
    /// (`POST /api/clients/{id}/disconnect`). `None` for unregistered
    /// streams, which then simply have no remote-shutdown path — see
    /// `web/stream.rs::StreamState::shutdown_rx`, whose contract this
    /// mirrors.
    shutdown_rx: Option<mpsc::Receiver<()>>,
    _cleanup: StreamCleanup,
    collector: EitPfCollector,
    gate: ProgramGate,
    deadline: DateTime<Utc>,
    /// RECORD must never continue after a broadcast receiver gap.  Once set,
    /// the stream yields one explicit I/O error and then remains terminated
    /// even if the HTTP body implementation polls it again.
    fatal: bool,
    /// Same single-service filter `GET /services/:id/stream` applies — see
    /// [`crate::web::stream::service_filtered_body_stream`]. Fed on *every*
    /// chunk, including those the gate withholds, so its PAT/PMT whitelist is
    /// already built when the gate opens and the recording does not start
    /// with a PSI-less lead-in.
    filter: TsServiceFilter,
    aligner: TsAligner,
}

/// Body stream for `GET /programs/:id/stream`: withholds every TS chunk
/// until the target event is observed as EIT[p/f] present on `target_sid`,
/// then passes chunks through (filtered down to `target_sid`, matching real
/// Mirakurun's per-service stream — see
/// [`crate::web::stream::service_filtered_body_stream`]) until a *different*
/// event becomes present, at which point the stream ends.
///
/// This endpoint is a RECORD path. If the underlying broadcast receiver
/// reports `Lagged`, silently skipping bytes would create a corrupt recording
/// while the HTTP request still looks successful. Such a gap is therefore a
/// fatal body error; the client may retry/reacquire, but recisdb-proxy never
/// pretends the recording remained lossless.
///
/// The chunk in which the gate transitions Waiting -> Streaming is forwarded
/// in full, not trimmed to start exactly at the EIT boundary: TS chunks are
/// not aligned to programme boundaries in the first place (a single 32/64KiB
/// broadcast chunk holds dozens of packets from every PID in the multiplex),
/// so "the first byte of the target programme" is not a well-defined offset
/// in a TS-passthrough model at all — the previous programme's tail packets
/// are already interleaved throughout any chunk that also carries the EIT
/// update announcing the switch. EPGStation only needs "recording starts at
/// or after present", not frame-accurate splicing (that is the downstream
/// recorder/demuxer's job), so this is an acceptable simplification.
///
/// `deadline`: once `Utc::now() >= deadline` while still `Waiting`, the
/// stream ends (empty body) rather than waiting forever — see
/// [`PRESENT_WAIT_GRACE`]. Checked once per chunk (not on a timer), so an
/// entirely silent multiplex (no EIT at all) would only be caught if some
/// other PID still carries the channel; this project has no independent
/// "give up if literally nothing was ever received" timeout at this layer
/// (the underlying tuner reader already applies its own read timeouts, see
/// `tuner/shared.rs`), so an actively broken tuner is not this function's
/// problem to solve twice.
pub(crate) fn gated_program_stream(
    rx: BodyReceiver,
    mut cleanup: StreamCleanup,
    target_sid: u16,
    target_event_id: u16,
    deadline: DateTime<Utc>,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static {
    let shutdown_rx = cleanup.take_shutdown();
    let state = GatedStreamState {
        rx,
        shutdown_rx,
        _cleanup: cleanup,
        collector: EitPfCollector::new(),
        gate: ProgramGate::new(target_sid, target_event_id),
        deadline,
        fatal: false,
        filter: TsServiceFilter::new(target_sid),
        aligner: TsAligner::new(),
    };

    stream::unfold(state, |mut state| async move {
        loop {
            if state.fatal || state.gate.is_ended() {
                return None;
            }

            // The deadline only bounds the *Waiting* phase (see
            // `PRESENT_WAIT_GRACE` doc comment) — once Streaming there is no
            // "gave up" condition, so the branch below is disabled via `if
            // !state.gate.is_streaming()` rather than racing a sleep that
            // could fire mid-programme. Recomputed every iteration (not
            // hoisted once before the loop) because `state.deadline` is
            // fixed but "how long from now" obviously is not; an
            // already-elapsed deadline maps to "fire immediately" (see
            // `deadline_to_instant`), so this also covers the case where the
            // grace period expired while this loop was blocked on the
            // previous `recv()`.
            let received = tokio::select! {
                // Dashboard-initiated disconnect: end the body, which drops
                // the cleanup guard (tuner subscription and dashboard
                // registration) just like a client hangup. Same wording as
                // `web/stream.rs::broadcast_to_body_stream`.
                _ = async {
                    match state.shutdown_rx.as_mut() {
                        Some(rx) => { rx.recv().await; }
                        // Unreachable: the guard below disables this branch.
                        None => std::future::pending::<()>().await,
                    }
                }, if state.shutdown_rx.is_some() => {
                    debug!("[mirakurun program stream] disconnect requested from the dashboard");
                    return None;
                }
                // Deadline elapsed while still Waiting, with no TS chunk
                // ever arriving to trigger the (former) per-chunk check —
                // an entirely silent multiplex would otherwise wait forever.
                _ = tokio::time::sleep_until(deadline_to_instant(state.deadline)), if !state.gate.is_streaming() => {
                    debug!(
                        "[mirakurun program stream] gave up waiting for sid={} event_id={} to become present \
                         (deadline elapsed)",
                        state.gate.target_sid, state.gate.target_event_id
                    );
                    return None;
                }
                received = state.rx.recv() => received,
            };

            match received {
                Ok(data) => {
                    // Gate observation runs unconditionally (including on
                    // chunks yielded once already Streaming) so an
                    // Streaming -> Ended transition is caught mid-programme,
                    // not just while still Waiting. It reads the *unfiltered*
                    // chunk: EIT survives filtering, but the gate decides
                    // whether this stream exists at all and must not depend
                    // on the filter having warmed up.
                    state.collector.process_ts_chunk(&data, &mut state.gate);

                    // Feed the filter regardless of gate state (see
                    // `GatedStreamState::filter`).
                    let filtered = state
                        .aligner
                        .push(&data)
                        .map(|chunk| state.filter.filter(&chunk))
                        .unwrap_or_default();

                    if state.gate.is_streaming() && !filtered.is_empty() {
                        return Some((Ok(Bytes::from(filtered)), state));
                    }
                    // Still waiting (or just transitioned to Ended on this
                    // very chunk, in which case there is nothing left to
                    // deliver) -> withhold this chunk and loop for the next.
                    continue;
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!(
                        "[mirakurun program stream] RECORD receiver lagged by {} chunks; terminating rather than silently corrupting the recording",
                        n
                    );
                    state.aligner.on_gap();
                    state._cleanup.set_disconnect_reason("record_broadcast_lag");
                    state.fatal = true;
                    let error = std::io::Error::new(
                        std::io::ErrorKind::Other,
                        format!("record stream lost {n} broadcast chunk(s)"),
                    );
                    return Some((Err(error), state));
                }
                // This endpoint is unconditionally RECORD, and the normal end
                // of a recording is the gate reaching `Ended` (handled at the
                // top of the loop), never the source disappearing. A closed
                // broadcast therefore means the tuner reader stopped under
                // us; ending the body normally would report a truncated
                // recording as a complete one.
                Err(broadcast::error::RecvError::Closed) => {
                    warn!(
                        "[mirakurun program stream] RECORD source closed before sid={} event_id={} ended; failing the response",
                        state.gate.target_sid, state.gate.target_event_id
                    );
                    state._cleanup.set_disconnect_reason("record_source_closed");
                    state.fatal = true;
                    let error = std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "record stream source closed",
                    );
                    return Some((Err(error), state));
                }
            }
        }
    })
}

// ============================================================================
// gated_tlv_program_stream (format=tlv)
// ============================================================================

struct GatedTlvStreamState {
    /// Raw MMT/TLV for the body. Declared before `_cleanup` so the tracked
    /// subscription is released before the cleanup guard checks for
    /// subscribers (same drop-order rule as `GatedStreamState`).
    rx: BodyReceiver,
    /// Converted TS of the same reception, read only for EIT[p/f]. Untracked
    /// locally (the TLV subscription is the claim); a companion lease when
    /// the source is a peer.
    gate_rx: broadcast::Receiver<Bytes>,
    shutdown_rx: Option<mpsc::Receiver<()>>,
    _cleanup: StreamCleanup,
    collector: EitPfCollector,
    gate: ProgramGate,
    deadline: DateTime<Utc>,
    fatal: bool,
    /// Fed only once the gate is open, so the first byte out is the first
    /// whole TLV packet after the target event became present.
    aligner: TlvAligner,
}

/// Body stream for `GET /programs/:id/stream?format=tlv`.
///
/// The gate is the same [`ProgramGate`] the TS endpoint uses, fed from the
/// converted TS of the same reception (`gate_rx`): every SI path in this
/// project reads TS (CLAUDE.md「変換を broadcast の後でやらない」), so the
/// EIT[p/f] decision is identical to the TS endpoint's. The body is the raw
/// TLV (`rx`), not filtered to one service — same as
/// `GET /services/:id/stream?format=tlv`.
///
/// Timing: the converter emits TS slightly after the TLV it came from, so
/// the gate opens and closes a little late relative to the TLV. The
/// recording therefore starts at or after "present" (what EPGStation needs)
/// and may carry a short tail of the next programme.
///
/// RECORD rules once the gate is open: a lagged or closed TLV receiver fails
/// the body. While still waiting nothing has been sent, so a TLV lag is
/// harmless and ignored. A lagged TS receiver only delays the gate (EIT[p/f]
/// repeats every few seconds); a closed one means the end of the programme
/// can no longer be seen, which fails the body.
pub(crate) fn gated_tlv_program_stream(
    rx: BodyReceiver,
    gate_rx: broadcast::Receiver<Bytes>,
    mut cleanup: StreamCleanup,
    target_sid: u16,
    target_event_id: u16,
    deadline: DateTime<Utc>,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static {
    let shutdown_rx = cleanup.take_shutdown();
    let state = GatedTlvStreamState {
        rx,
        gate_rx,
        shutdown_rx,
        _cleanup: cleanup,
        collector: EitPfCollector::new(),
        gate: ProgramGate::new(target_sid, target_event_id),
        deadline,
        fatal: false,
        aligner: TlvAligner::new(),
    };

    stream::unfold(state, |mut state| async move {
        loop {
            if state.fatal || state.gate.is_ended() {
                return None;
            }

            enum Event {
                Gate(Result<Bytes, broadcast::error::RecvError>),
                Body(Result<Bytes, broadcast::error::RecvError>),
            }

            let event = tokio::select! {
                _ = async {
                    match state.shutdown_rx.as_mut() {
                        Some(rx) => { rx.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                }, if state.shutdown_rx.is_some() => {
                    debug!("[mirakurun program stream] disconnect requested from the dashboard");
                    return None;
                }
                _ = tokio::time::sleep_until(deadline_to_instant(state.deadline)), if !state.gate.is_streaming() => {
                    debug!(
                        "[mirakurun program stream] gave up waiting for sid={} event_id={} to become present \
                         (deadline elapsed, tlv)",
                        state.gate.target_sid, state.gate.target_event_id
                    );
                    return None;
                }
                received = state.gate_rx.recv() => Event::Gate(received),
                received = state.rx.recv() => Event::Body(received),
            };

            match event {
                Event::Gate(Ok(ts)) => {
                    state.collector.process_ts_chunk(&ts, &mut state.gate);
                }
                Event::Gate(Err(broadcast::error::RecvError::Lagged(n))) => {
                    debug!(
                        "[mirakurun program stream] TLV gate's TS receiver lagged by {} chunks; EIT[p/f] repeats, continuing",
                        n
                    );
                }
                Event::Gate(Err(broadcast::error::RecvError::Closed)) => {
                    warn!(
                        "[mirakurun program stream] TS source for the TLV gate closed before sid={} event_id={} ended; failing the response",
                        state.gate.target_sid, state.gate.target_event_id
                    );
                    state._cleanup.set_disconnect_reason("record_source_closed");
                    state.fatal = true;
                    let error = std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "record stream gate source closed",
                    );
                    return Some((Err(error), state));
                }
                Event::Body(Ok(data)) => {
                    if !state.gate.is_streaming() {
                        continue;
                    }
                    let aligned = state.aligner.push_bytes(data);
                    if aligned.is_empty() {
                        continue;
                    }
                    state._cleanup.record_sent(aligned.len());
                    return Some((Ok(aligned), state));
                }
                Event::Body(Err(broadcast::error::RecvError::Lagged(n))) => {
                    if !state.gate.is_streaming() {
                        debug!(
                            "[mirakurun program stream] TLV receiver lagged by {} chunks before the gate opened",
                            n
                        );
                        continue;
                    }
                    warn!(
                        "[mirakurun program stream] RECORD TLV receiver lagged by {} chunks; terminating rather than silently corrupting the recording",
                        n
                    );
                    state._cleanup.set_disconnect_reason("record_broadcast_lag");
                    state.fatal = true;
                    let error = std::io::Error::other(format!("tlv stream lagged by {n} chunks"));
                    return Some((Err(error), state));
                }
                Event::Body(Err(broadcast::error::RecvError::Closed)) => {
                    warn!(
                        "[mirakurun program stream] RECORD TLV source closed before sid={} event_id={} ended; failing the response",
                        state.gate.target_sid, state.gate.target_event_id
                    );
                    state._cleanup.set_disconnect_reason("record_source_closed");
                    state.fatal = true;
                    let error = std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "record stream source closed",
                    );
                    return Some((Err(error), state));
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `/programs/:id/stream` is unconditionally RECORD: the source
    /// disappearing (tuner reader stopped, peer node killed) must fail the
    /// body, not end it as if the programme had finished. EPGStation reads a
    /// clean end of a `200 OK` body as a successful recording.
    #[tokio::test]
    async fn a_closed_source_fails_the_record_body() {
        use futures::StreamExt;
        use tokio::sync::broadcast;

        let (tx, rx) = broadcast::channel::<bytes::Bytes>(4);
        let cleanup = StreamCleanup::tuner_only(
            crate::tuner::SharedTuner::new(crate::tuner::ChannelKey::simple("/dev/test", 1), 2),
            std::sync::Arc::new(crate::tuner::TunerPool::new(4)),
        );
        // Far-future deadline so the "gave up waiting" branch cannot be what
        // ends this stream.
        let deadline = Utc::now() + chrono::Duration::hours(1);
        let stream = gated_program_stream(BodyReceiver::Remote(rx), cleanup, 1024, 5, deadline);
        futures::pin_mut!(stream);

        drop(tx);

        let first = stream
            .next()
            .await
            .expect("a closed RECORD source must be reported");
        let err = first.expect_err("the body must terminate with an error");
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
        assert!(
            stream.next().await.is_none(),
            "the stream must end after the fatal error"
        );
    }

    fn crc32_mpeg2(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            crc ^= (byte as u32) << 24;
            for _ in 0..8 {
                crc = if crc & 0x8000_0000 != 0 {
                    (crc << 1) ^ 0x04C1_1DB7
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    /// One TS packet carrying an EIT[p/f] actual section (0x4E) whose first
    /// event is `event_id` on `sid`.
    fn eit_pf_packet(sid: u16, section_number: u8, event_id: u16, cc: u8) -> bytes::Bytes {
        let mut body = Vec::new();
        body.extend_from_slice(&0x0001u16.to_be_bytes()); // transport_stream_id
        body.extend_from_slice(&0x0004u16.to_be_bytes()); // original_network_id
        body.extend_from_slice(&[section_number, 0x4E]); // segment_last_section_number, last_table_id
        body.extend_from_slice(&event_id.to_be_bytes());
        body.extend_from_slice(&[0xE0, 0x00, 0x00, 0x00, 0x00]); // start_time (MJD+BCD)
        body.extend_from_slice(&[0x00, 0x30, 0x00]); // duration 30 min
        body.extend_from_slice(&[0x80, 0x00]); // running_status=4, no descriptors
        let section_length = 5 + body.len() + 4;
        let mut section = vec![
            table_id::EIT_PF_ACTUAL,
            0xF0 | ((section_length >> 8) as u8 & 0x0F),
            section_length as u8,
        ];
        section.extend_from_slice(&sid.to_be_bytes());
        section.extend_from_slice(&[0xC1, section_number, 0x01]);
        section.extend_from_slice(&body);
        let crc = crc32_mpeg2(&section);
        section.extend_from_slice(&crc.to_be_bytes());

        let mut packet = vec![0xFF; TS_PACKET_SIZE];
        packet[0] = 0x47;
        packet[1] = 0x40; // PUSI, PID 0x0012
        packet[2] = crate::ts_analyzer::pid::EIT as u8;
        packet[3] = 0x10 | (cc & 0x0F);
        packet[4] = 0x00;
        packet[5..5 + section.len()].copy_from_slice(&section);
        bytes::Bytes::from(packet)
    }

    fn tlv_packet(payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0x7F, 0x02];
        packet.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        packet.extend_from_slice(payload);
        packet
    }

    fn test_cleanup() -> StreamCleanup {
        StreamCleanup::tuner_only(
            crate::tuner::SharedTuner::new(crate::tuner::ChannelKey::simple("/dev/test", 1), 2),
            std::sync::Arc::new(crate::tuner::TunerPool::new(4)),
        )
    }

    #[test]
    fn the_test_eit_packet_reaches_the_gate() {
        let mut collector = EitPfCollector::new();
        let mut gate = ProgramGate::new(100, 5);
        collector.process_ts_chunk(&eit_pf_packet(100, 0, 5, 0), &mut gate);
        assert!(gate.is_streaming());
    }

    /// `format=tlv`: the body withholds TLV until the TS EIT says the target
    /// event is present, starts on a TLV packet boundary, and ends when a
    /// different event becomes present.
    #[tokio::test]
    async fn tlv_program_stream_is_gated_by_the_ts_eit() {
        use futures::StreamExt;
        use tokio::sync::broadcast;

        let (body_tx, body_rx) = broadcast::channel::<bytes::Bytes>(16);
        let (gate_tx, gate_rx) = broadcast::channel::<bytes::Bytes>(16);
        let deadline = Utc::now() + chrono::Duration::hours(1);
        let stream = gated_tlv_program_stream(
            BodyReceiver::Remote(body_rx),
            gate_rx,
            test_cleanup(),
            100,
            5,
            deadline,
        );
        futures::pin_mut!(stream);
        let quiet = Duration::from_millis(50);

        // Before the target is present: TLV is withheld.
        let _ = gate_tx.send(eit_pf_packet(100, 0, 4, 0));
        let _ = body_tx.send(bytes::Bytes::from(tlv_packet(&[0xAA; 8])));
        assert!(tokio::time::timeout(quiet, stream.next()).await.is_err());

        // Target becomes present.
        let _ = gate_tx.send(eit_pf_packet(100, 0, 5, 1));
        assert!(tokio::time::timeout(quiet, stream.next()).await.is_err());

        // The first chunk after opening starts mid-packet; output starts at
        // the next packet boundary.
        let p1 = tlv_packet(&[1; 6]);
        let p2 = tlv_packet(&[2; 6]);
        let p3 = tlv_packet(&[3; 2]);
        let mut chunk = vec![0x33, 0x44];
        chunk.extend_from_slice(&p1);
        chunk.extend_from_slice(&p2);
        chunk.extend_from_slice(&p3);
        let _ = body_tx.send(bytes::Bytes::from(chunk));
        let out = tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("the open gate must forward TLV")
            .unwrap()
            .unwrap();
        let mut expected = p1.clone();
        expected.extend_from_slice(&p2);
        expected.extend_from_slice(&p3);
        assert_eq!(out.as_ref(), expected.as_slice());

        // A different event becomes present: the stream ends cleanly.
        let _ = gate_tx.send(eit_pf_packet(100, 0, 6, 2));
        let end = tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("the gate must end the stream");
        assert!(end.is_none());
    }

    #[tokio::test]
    async fn tlv_program_stream_fails_when_the_gate_source_closes() {
        use futures::StreamExt;
        use tokio::sync::broadcast;

        let (_body_tx, body_rx) = broadcast::channel::<bytes::Bytes>(4);
        let (gate_tx, gate_rx) = broadcast::channel::<bytes::Bytes>(4);
        let deadline = Utc::now() + chrono::Duration::hours(1);
        let stream = gated_tlv_program_stream(
            BodyReceiver::Remote(body_rx),
            gate_rx,
            test_cleanup(),
            100,
            5,
            deadline,
        );
        futures::pin_mut!(stream);
        drop(gate_tx);
        let err = stream.next().await.unwrap().unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn tlv_program_stream_lag_is_fatal_only_after_the_gate_opens() {
        use futures::StreamExt;
        use tokio::sync::broadcast;

        let (body_tx, body_rx) = broadcast::channel::<bytes::Bytes>(2);
        let (gate_tx, gate_rx) = broadcast::channel::<bytes::Bytes>(4);
        let deadline = Utc::now() + chrono::Duration::hours(1);
        let stream = gated_tlv_program_stream(
            BodyReceiver::Remote(body_rx),
            gate_rx,
            test_cleanup(),
            100,
            5,
            deadline,
        );
        futures::pin_mut!(stream);
        let quiet = Duration::from_millis(50);

        // Lag while waiting: ignored.
        for _ in 0..5 {
            let _ = body_tx.send(bytes::Bytes::from(tlv_packet(&[0])));
        }
        assert!(tokio::time::timeout(quiet, stream.next()).await.is_err());

        let _ = gate_tx.send(eit_pf_packet(100, 0, 5, 0));
        assert!(tokio::time::timeout(quiet, stream.next()).await.is_err());

        // Lag while streaming: RECORD fails.
        for _ in 0..5 {
            let _ = body_tx.send(bytes::Bytes::from(tlv_packet(&[1])));
        }
        let err = tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(err.to_string().contains("lagged"), "{err}");
        assert!(stream.next().await.is_none());
    }

    // ------------------------------------------------------------------
    // ProgramGate
    // ------------------------------------------------------------------

    #[test]
    fn waits_until_target_event_becomes_present() {
        let mut gate = ProgramGate::new(100, 5);
        assert!(!gate.is_streaming());

        // A different event is present -> keep waiting.
        gate.observe_eit_pf_actual(0, 100, 4);
        assert!(!gate.is_streaming());
        assert!(!gate.is_ended());

        // Target event becomes present -> streaming.
        gate.observe_eit_pf_actual(0, 100, 5);
        assert!(gate.is_streaming());
    }

    #[test]
    fn ends_when_a_different_event_becomes_present_after_streaming() {
        let mut gate = ProgramGate::new(100, 5);
        gate.observe_eit_pf_actual(0, 100, 5);
        assert!(gate.is_streaming());

        gate.observe_eit_pf_actual(0, 100, 6);
        assert!(gate.is_ended());
        assert!(!gate.is_streaming());
    }

    #[test]
    fn ignores_other_services_present_following() {
        let mut gate = ProgramGate::new(100, 5);
        // Present event 5 on an unrelated service must not open the gate.
        gate.observe_eit_pf_actual(0, 999, 5);
        assert!(!gate.is_streaming());
    }

    #[test]
    fn ignores_following_sections() {
        let mut gate = ProgramGate::new(100, 5);
        // section_number == 1 (following) carries no "present" information.
        gate.observe_eit_pf_actual(1, 100, 5);
        assert!(!gate.is_streaming());
    }

    #[test]
    fn state_is_stable_with_no_observations() {
        let gate = ProgramGate::new(100, 5);
        assert!(!gate.is_streaming());
        assert!(!gate.is_ended());
        // No `observe_*` calls at all -> state never changes on its own.
    }

    #[test]
    fn stays_ended_once_ended_even_if_target_reappears() {
        let mut gate = ProgramGate::new(100, 5);
        gate.observe_eit_pf_actual(0, 100, 5);
        gate.observe_eit_pf_actual(0, 100, 6);
        assert!(gate.is_ended());

        // Target event id somehow observed present again (e.g. EIT
        // inconsistency/rewind) must not resurrect the gate.
        gate.observe_eit_pf_actual(0, 100, 5);
        assert!(gate.is_ended());
        assert!(!gate.is_streaming());
    }

    #[test]
    fn other_table_ids_are_never_fed_to_observe_but_would_be_meaningless_if_they_were() {
        // This test documents the contract at the `EitPfCollector` level:
        // only table_id == EIT_PF_ACTUAL (0x4E) sections are ever passed to
        // `observe_eit_pf_actual`. `EitPfCollector::process_section` enforces
        // this before calling the gate at all, so 0x4F/schedule sections
        // never reach `ProgramGate` in the first place.
        assert_eq!(table_id::EIT_PF_OTHER, 0x4F);
        assert_eq!(table_id::EIT_PF_ACTUAL, 0x4E);
    }
}
