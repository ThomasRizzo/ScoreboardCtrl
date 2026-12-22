//! SK2229R UART clock frames (38400 8N1), captured on UART1 GP21.
//!
//! Repeating 6-byte packet:
//! `60 | chk | unk0 | minutes | seconds | unk1`
//!
//! Minutes and seconds are raw binary (not BCD, not inverted). `chk` changes
//! with the payload (algorithm still unknown). `unk0`/`unk1` have been 0 while
//! only the clock was running.

pub const PACKET_LEN: usize = 6;
pub const PACKET_SOF: u8 = 0x60;
pub const PACKET_MIN_INDEX: usize = 3;
pub const PACKET_SEC_INDEX: usize = 4;

pub const MAX_MINUTES: u8 = 99;
pub const MAX_SECONDS: u8 = 59;

/// Milliseconds the displayed time may sit unchanged before we treat the
/// clock as stopped. Physical start/stop/reset/min/sec on the SK2229R all
/// show up as UART MM:SS changes; GPIO pulses must not own this flag.
pub const STOPPED_AFTER_MS: u64 = 2000;

/// Parse a 6-byte SK2229R frame into `(minutes, seconds)`.
pub fn parse_clock_packet(pkt: &[u8; PACKET_LEN]) -> Option<(u8, u8)> {
    if pkt[0] != PACKET_SOF {
        return None;
    }
    let minutes = pkt[PACKET_MIN_INDEX];
    let seconds = pkt[PACKET_SEC_INDEX];
    if minutes > MAX_MINUTES || seconds > MAX_SECONDS {
        return None;
    }
    Some((minutes, seconds))
}

pub const fn total_seconds(min: u8, sec: u8) -> u16 {
    (min as u16) * 60 + (sec as u16)
}

/// Largest change, in seconds, accepted from one trusted frame to the next
/// without confirmation. Covers a tick plus one lost frame.
pub const JUMP_TOLERANCE_S: u16 = 2;

/// What one UART byte did to the framer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Push {
    /// Byte seen while hunting for `PACKET_SOF`; dropped.
    Skip,
    /// Byte added to a frame that is not complete yet.
    Partial,
    /// A full 6-byte frame. The clock is `Some` only when the frame is valid
    /// and the time is trusted (see [`ClockFramer`]).
    Frame([u8; PACKET_LEN], Option<(u8, u8)>),
}

/// Byte-at-a-time SK2229R frame decoder with resync and jump confirmation.
///
/// - Hunts for `PACKET_SOF`, then collects `PACKET_LEN` bytes.
/// - A rejected frame is rescanned for a later `PACKET_SOF`, so a stray or
///   dropped byte costs at most the frames it touched.
/// - The checksum is not decoded yet, so a misaligned frame can still pass the
///   range check. A time within `JUMP_TOLERANCE_S` of the last trusted time
///   is accepted at once; any other time must be followed by a frame within
///   that tolerance of it.
pub struct ClockFramer {
    buf: [u8; PACKET_LEN],
    len: usize,
    last: Option<(u8, u8)>,
    candidate: Option<(u8, u8)>,
}

impl ClockFramer {
    pub const fn new() -> Self {
        Self {
            buf: [0; PACKET_LEN],
            len: 0,
            last: None,
            candidate: None,
        }
    }

    /// Drop any half-built frame (e.g. after a UART error).
    pub fn reset(&mut self) {
        self.len = 0;
    }

    pub fn push(&mut self, byte: u8) -> Push {
        if self.len == 0 && byte != PACKET_SOF {
            return Push::Skip;
        }
        self.buf[self.len] = byte;
        self.len += 1;
        if self.len < PACKET_LEN {
            return Push::Partial;
        }
        let pkt = self.buf;
        self.len = 0;
        match parse_clock_packet(&pkt) {
            Some(clock) => Push::Frame(pkt, self.confirm(clock)),
            None => {
                self.rescan(&pkt);
                Push::Frame(pkt, None)
            }
        }
    }

    fn rescan(&mut self, pkt: &[u8; PACKET_LEN]) {
        if let Some(i) = pkt[1..].iter().position(|&b| b == PACKET_SOF) {
            let start = i + 1;
            let n = PACKET_LEN - start;
            self.buf[..n].copy_from_slice(&pkt[start..]);
            self.len = n;
        }
    }

    fn confirm(&mut self, clock: (u8, u8)) -> Option<(u8, u8)> {
        let near = |a: Option<(u8, u8)>| {
            a.is_some_and(|(m, s)| {
                total_seconds(m, s).abs_diff(total_seconds(clock.0, clock.1)) <= JUMP_TOLERANCE_S
            })
        };
        // Near the candidate (not equal) so a jump made while the clock runs
        // still confirms when the next frame has already ticked.
        if near(self.last) || near(self.candidate) {
            self.last = Some(clock);
            self.candidate = None;
            Some(clock)
        } else {
            self.candidate = Some(clock);
            None
        }
    }
}

impl Default for ClockFramer {
    fn default() -> Self {
        Self::new()
    }
}

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Write `aa bb cc` into `out`. Returns bytes written.
pub fn write_hex(data: &[u8], out: &mut [u8]) -> usize {
    let mut i = 0;
    for (k, &b) in data.iter().enumerate() {
        let need = if k == 0 { 2 } else { 3 };
        if i + need > out.len() {
            break;
        }
        if k > 0 {
            out[i] = b' ';
            i += 1;
        }
        out[i] = HEX[(b >> 4) as usize];
        out[i + 1] = HEX[(b & 0x0f) as usize];
        i += 2;
    }
    i
}

/// Stopped if MM:SS is `00:00` or unchanged for ≥2 s; otherwise running.
pub fn clock_is_running(min: u8, sec: u8, unchanged_ms: u64) -> bool {
    total_seconds(min, sec) != 0 && unchanged_ms < STOPPED_AFTER_MS
}

/// GP1 is a toggle. Pulse when the effective run state disagrees with the
/// request. `want_running` is `Some` for `/start` and `/stop`, `None` for the
/// raw `/start-stop` toggle (always pulse).
pub fn start_stop_pulse_needed(effective_running: bool, want_running: Option<bool>) -> bool {
    match want_running {
        Some(want) => want != effective_running,
        None => true,
    }
}

/// Drop a pending desired run state once UART agrees, or once the freeze
/// window has elapsed without confirmation (missed pulse, or start at 00:00).
pub fn resolve_pending_running(
    pending: Option<bool>,
    uart_running: bool,
    pending_age_ms: u64,
) -> Option<bool> {
    match pending {
        Some(want) if want != uart_running && pending_age_ms < STOPPED_AFTER_MS => pending,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(min: u8, sec: u8) -> [u8; 6] {
        [0x60, 0x00, 0x00, min, sec, 0x00]
    }

    #[test]
    fn parse_captured_countdown_frames() {
        assert_eq!(
            parse_clock_packet(&[0x60, 0x7a, 0x00, 0x02, 0x06, 0x00]),
            Some((2, 6))
        );
        assert_eq!(
            parse_clock_packet(&[0x60, 0x3c, 0x00, 0x01, 0x3b, 0x00]),
            Some((1, 59))
        );
        assert_eq!(parse_clock_packet(&pkt(7, 30)), Some((7, 30)));
    }

    #[test]
    fn parse_rejects_bad_sof_or_range() {
        assert_eq!(
            parse_clock_packet(&[0x00, 0x7a, 0x00, 0x02, 0x06, 0x00]),
            None
        );
        assert_eq!(parse_clock_packet(&pkt(100, 0)), None);
        assert_eq!(parse_clock_packet(&pkt(0, 60)), None);
    }

    #[test]
    fn running_from_time_updates() {
        assert!(!clock_is_running(0, 0, 0));
        assert!(!clock_is_running(0, 0, 500));
        assert!(clock_is_running(7, 30, 0));
        assert!(clock_is_running(7, 29, 500));
        assert!(clock_is_running(7, 30, STOPPED_AFTER_MS - 1));
        assert!(!clock_is_running(7, 30, STOPPED_AFTER_MS));
        assert!(clock_is_running(7, 30, 0));
    }

    #[test]
    fn write_hex_spaces() {
        let mut out = [0u8; 16];
        let n = write_hex(&[0x00, 0xab, 0x3f], &mut out);
        assert_eq!(&out[..n], b"00 ab 3f");
    }

    #[test]
    fn start_stop_idempotent_until_uart() {
        // /start while stopped, then a retry that already believes running.
        assert!(start_stop_pulse_needed(false, Some(true)));
        assert!(!start_stop_pulse_needed(true, Some(true)));
        // /stop while running, then a retry that already believes stopped.
        assert!(start_stop_pulse_needed(true, Some(false)));
        assert!(!start_stop_pulse_needed(false, Some(false)));
        // Opposite request reverses; raw toggle always pulses.
        assert!(start_stop_pulse_needed(true, Some(false)));
        assert!(start_stop_pulse_needed(false, Some(true)));
        assert!(start_stop_pulse_needed(false, None));
        assert!(start_stop_pulse_needed(true, None));
    }

    #[test]
    fn pending_clears_when_uart_matches_or_times_out() {
        assert_eq!(resolve_pending_running(Some(true), false, 0), Some(true));
        assert_eq!(resolve_pending_running(Some(true), true, 100), None);
        assert_eq!(
            resolve_pending_running(Some(true), false, STOPPED_AFTER_MS),
            None
        );
        assert_eq!(resolve_pending_running(Some(false), true, 500), Some(false));
        assert_eq!(
            resolve_pending_running(Some(false), true, STOPPED_AFTER_MS - 1),
            Some(false)
        );
        assert_eq!(resolve_pending_running(Some(false), false, 500), None);
        assert_eq!(resolve_pending_running(None, true, 0), None);
    }

    fn feed(f: &mut ClockFramer, bytes: &[u8]) -> Vec<Option<(u8, u8)>> {
        bytes
            .iter()
            .filter_map(|&b| match f.push(b) {
                Push::Frame(_, c) => Some(c),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn framer_needs_two_frames_to_trust_first_time() {
        let mut f = ClockFramer::new();
        assert_eq!(feed(&mut f, &pkt(7, 30)), vec![None]);
        assert_eq!(feed(&mut f, &pkt(7, 30)), vec![Some((7, 30))]);
        // Countdown ticks (including minute rollover) pass at once.
        assert_eq!(feed(&mut f, &pkt(7, 29)), vec![Some((7, 29))]);
        let mut f = ClockFramer::new();
        feed(&mut f, &pkt(7, 0));
        feed(&mut f, &pkt(7, 0));
        assert_eq!(feed(&mut f, &pkt(6, 59)), vec![Some((6, 59))]);
    }

    #[test]
    fn framer_confirms_jump_while_running() {
        let mut f = ClockFramer::new();
        feed(&mut f, &pkt(3, 12));
        feed(&mut f, &pkt(3, 12));
        assert_eq!(feed(&mut f, &pkt(7, 30)), vec![None]);
        assert_eq!(feed(&mut f, &pkt(7, 29)), vec![Some((7, 29))]);
    }

    #[test]
    fn framer_holds_a_single_jump_until_repeated() {
        let mut f = ClockFramer::new();
        feed(&mut f, &pkt(7, 30));
        feed(&mut f, &pkt(7, 30));
        assert_eq!(feed(&mut f, &pkt(30, 0)), vec![None]);
        assert_eq!(feed(&mut f, &pkt(7, 29)), vec![Some((7, 29))]);
        assert_eq!(feed(&mut f, &pkt(6, 0)), vec![None]);
        assert_eq!(feed(&mut f, &pkt(6, 0)), vec![Some((6, 0))]);
    }

    #[test]
    fn framer_resyncs_after_dropped_byte() {
        let mut f = ClockFramer::new();
        feed(&mut f, &pkt(7, 30));
        feed(&mut f, &pkt(7, 30));
        // Frame for 07:29 loses its seconds byte; the next frame's SOF is
        // swallowed as byte 6, so the shifted frame reads 07:00. It must not be
        // trusted, and decoding must be back in step by the following frame.
        // 07:27 is 3 s from the last trusted time, so it needs one more frame.
        let mut bytes = vec![0x60, 0x11, 0x00, 7, 0x00];
        bytes.extend_from_slice(&pkt(7, 28));
        bytes.extend_from_slice(&pkt(7, 27));
        bytes.extend_from_slice(&pkt(7, 26));
        let got = feed(&mut f, &bytes);
        assert_eq!(got, vec![None, None, Some((7, 26))]);
    }

    #[test]
    fn framer_rescans_rejected_frame_for_sof() {
        let mut f = ClockFramer::new();
        // Garbage frame (seconds out of range) with a real frame starting at
        // its byte 3.
        let mut bytes = vec![0x60, 0x00, 0x00, 0x60, 0xff, 0x00];
        bytes.extend_from_slice(&[7, 30, 0x00]);
        bytes.extend_from_slice(&pkt(7, 30));
        let got = feed(&mut f, &bytes);
        assert_eq!(got, vec![None, None, Some((7, 30))]);
    }
}
