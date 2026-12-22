//! Adaptive Mirko sync polling, meeting-window checks and next-due state (S6-10).
//!
//! This module is the Rust counterpart of legacy Mirko `mirko/scheduler.py`
//! plus `poll` defaults from `mirko/config.py`:
//!
//! * [`meeting_is_active`] checks whether a moment falls on a configured ISO
//!   date and inside the configured local hours (`start <= local_time <= end`,
//!   inclusive at both boundaries, matching legacy Python `datetime.time`
//!   comparison). Meeting days outside the configured hours or dates are idle.
//! * [`current_interval_s`] selects `meeting_interval_s` while a meeting is
//!   active and `idle_interval_s` otherwise. [`mail_interval_s`] exposes the
//!   independent mail poll interval.
//! * [`compute_backoff`] applies legacy exponential backoff:
//!   `min(base * 2^min(failures, 16), backoff_max_s)` for `failures > 0`.
//!   The cap is applied before jitter, exactly like legacy.
//! * [`next_interval_s`] applies configurable jitter (`±jitter` fraction) and
//!   clamps to at least one second. Jitter is injected through
//!   [`JitterSource`] so tests and callers are deterministic.
//! * [`next_due_at`] / [`schedule_next_due`] / [`schedule_mail_next_due`]
//!   calculate next-due instants and return `None` when `poll.auto_sync` is
//!   disabled.
//! * [`SyncScheduler`] is a synchronous state machine (no threads, sleeps or
//!   wall-clock reads) modelling legacy `SyncScheduler`'s failure counter,
//!   health, error and next-due transitions, with persistence through the
//!   `sync_state` helpers in [`crate::manifest`].
//!
//! # Timezone seam and tzdb limitation
//!
//! The workspace intentionally has no `chrono-tz`/tzdb dependency. A meeting
//! timezone is validated as a safe IANA-style name, but only UTC and fixed
//! offsets can be resolved from the name alone:
//!
//! * `UTC`, `Etc/UTC`, `GMT`, `Etc/GMT`, `Z` — UTC;
//! * `UTC±HH`, `UTC±HH:MM`, `GMT±HH`, `GMT±HH:MM` — explicit offset;
//! * `Etc/GMT±N` (`N` in `0..=14`) — IANA/POSIX inverted sign convention
//!   (`Etc/GMT+5` is UTC-5, `Etc/GMT-5` is UTC+5).
//!
//! For IANA zone names such as `Europe/Prague`, [`FixedOffsetClock`] returns
//! [`SchedulerError::UnresolvedTimezone`] instead of silently falling back to
//! UTC. Callers supply the offset/local time through the [`MeetingClock`] seam:
//! [`meeting_is_active_local`] accepts an already-resolved local date/time,
//! [`OffsetClock`] applies a caller-provided resolved offset for that instant,
//! and a custom [`MeetingClock`] can later perform real tzdb resolution (or
//! S6-27 can inject a per-snapshot offset resolver). Daylight-saving
//! transitions are therefore the caller's responsibility until a tzdb-backed
//! resolver is added.
//!
//! Validation of days/hours returns typed [`SchedulerError`] values; no
//! function in this module panics on user input.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Duration, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use thiserror::Error;

use crate::config::{MeetingConfig, MeetingSettings, PollSettings};
use crate::manifest::{
    format_timestamp, record_sync_attempt, set_sync_next_due, ManifestError, SyncHealth, SyncState,
};
use rusqlite::Connection;

/// Maximum number of characters retained in a recorded scheduler error.
pub const MAX_ERROR_CHARS: usize = 2000;

/// Maximum fixed UTC offset accepted for timezone names (`±14:00`).
const MAX_OFFSET_SECONDS: i32 = 14 * 60 * 60;

/// Typed scheduler calculation/validation errors.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SchedulerError {
    #[error("invalid timezone {timezone:?}: {reason}")]
    InvalidTimezone {
        timezone: String,
        reason: &'static str,
    },

    #[error(
        "timezone {timezone:?} cannot be resolved without a tz database; \
         supply a local date/time or a resolved fixed offset"
    )]
    UnresolvedTimezone { timezone: String },

    #[error("meeting.days[{index}]: not an ISO date: {value:?}")]
    InvalidDay { index: usize, value: String },

    #[error("meeting.hours.{field}: must be HH:MM, got {value:?}")]
    InvalidTime { field: &'static str, value: String },

    #[error("meeting.hours: start must be before end (start={start:?}, end={end:?})")]
    InvalidHours { start: String, end: String },

    #[error("poll.{field}: {message}")]
    InvalidPoll {
        field: &'static str,
        message: String,
    },

    #[error("invalid local date/time: {value:?}")]
    InvalidLocalDateTime { value: String },
}

/// Typed errors from persisting scheduler state into `sync_state`.
#[derive(Debug, Error)]
pub enum SchedulerStoreError {
    #[error(transparent)]
    Manifest(#[from] ManifestError),

    #[error("no sync attempt has been recorded yet")]
    NoAttemptRecorded,
}

/// Resolved local meeting date and time (timezone-free).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalDateTime {
    pub date: NaiveDate,
    pub time: NaiveTime,
}

impl LocalDateTime {
    pub const fn new(date: NaiveDate, time: NaiveTime) -> Self {
        Self { date, time }
    }

    pub fn from_naive(value: NaiveDateTime) -> Self {
        Self {
            date: value.date(),
            time: value.time(),
        }
    }

    pub fn to_naive(self) -> NaiveDateTime {
        NaiveDateTime::new(self.date, self.time)
    }
}

impl From<NaiveDateTime> for LocalDateTime {
    fn from(value: NaiveDateTime) -> Self {
        Self::from_naive(value)
    }
}

impl FromStr for LocalDateTime {
    type Err = SchedulerError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S") {
            return Ok(Self::from_naive(parsed));
        }
        if let Ok(parsed) = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f") {
            return Ok(Self::from_naive(parsed));
        }
        Err(SchedulerError::InvalidLocalDateTime {
            value: value.to_owned(),
        })
    }
}

/// Injected clock seam resolving a UTC instant to meeting-local date/time.
pub trait MeetingClock {
    /// Resolve `moment` in `timezone` to a local date/time.
    fn local_datetime(
        &self,
        timezone: &str,
        moment: DateTime<Utc>,
    ) -> Result<LocalDateTime, SchedulerError>;
}

impl<F> MeetingClock for F
where
    F: Fn(&str, DateTime<Utc>) -> Result<LocalDateTime, SchedulerError>,
{
    fn local_datetime(
        &self,
        timezone: &str,
        moment: DateTime<Utc>,
    ) -> Result<LocalDateTime, SchedulerError> {
        self(timezone, moment)
    }
}

/// Default clock resolving UTC and fixed-offset timezone names only.
///
/// IANA zone names return [`SchedulerError::UnresolvedTimezone`] rather than
/// assuming UTC; see the module docs for the tzdb limitation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FixedOffsetClock;

impl FixedOffsetClock {
    pub const fn new() -> Self {
        Self
    }
}

impl MeetingClock for FixedOffsetClock {
    fn local_datetime(
        &self,
        timezone: &str,
        moment: DateTime<Utc>,
    ) -> Result<LocalDateTime, SchedulerError> {
        match parse_fixed_offset_timezone(timezone)? {
            Some(offset) => Ok(local_in_offset(moment, offset)),
            None => Err(SchedulerError::UnresolvedTimezone {
                timezone: timezone.to_owned(),
            }),
        }
    }
}

/// Caller-provided resolved fixed offset (for example an IANA zone's offset at
/// one specific instant, resolved by the caller).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OffsetClock {
    offset: FixedOffset,
}

impl OffsetClock {
    pub const fn new(offset: FixedOffset) -> Self {
        Self { offset }
    }

    /// Build from an east-of-UTC offset in seconds (`±14:00` max).
    pub fn from_seconds(offset_seconds: i32) -> Result<Self, SchedulerError> {
        if !(-MAX_OFFSET_SECONDS..=MAX_OFFSET_SECONDS).contains(&offset_seconds) {
            return Err(SchedulerError::InvalidTimezone {
                timezone: format!("UTC offset {offset_seconds}s"),
                reason: "offset must be between -14:00 and +14:00",
            });
        }
        let offset =
            FixedOffset::east_opt(offset_seconds).ok_or(SchedulerError::InvalidTimezone {
                timezone: format!("UTC offset {offset_seconds}s"),
                reason: "offset out of range",
            })?;
        Ok(Self { offset })
    }

    pub const fn offset(self) -> FixedOffset {
        self.offset
    }
}

impl MeetingClock for OffsetClock {
    fn local_datetime(
        &self,
        timezone: &str,
        moment: DateTime<Utc>,
    ) -> Result<LocalDateTime, SchedulerError> {
        // Validate the configured timezone name, but apply the caller-supplied
        // resolved offset for this instant.
        parse_fixed_offset_timezone(timezone)?;
        Ok(local_in_offset(moment, self.offset))
    }
}

fn local_in_offset(moment: DateTime<Utc>, offset: FixedOffset) -> LocalDateTime {
    LocalDateTime::from_naive(moment.with_timezone(&offset).naive_local())
}

/// Validated meeting window (days, hours and timezone name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingWindow {
    days: BTreeSet<NaiveDate>,
    start: NaiveTime,
    end: NaiveTime,
    timezone: String,
}

impl MeetingWindow {
    /// Parse and validate meeting days/hours and the timezone name shape.
    ///
    /// An empty `days` list is valid and means the meeting is never active
    /// (legacy parity). Invalid dates, `HH:MM` values, `start >= end`, or an
    /// invalid timezone name are typed errors.
    pub fn from_settings(settings: &MeetingSettings) -> Result<Self, SchedulerError> {
        parse_fixed_offset_timezone(&settings.timezone)?;
        let mut days = BTreeSet::new();
        for (index, raw) in settings.days.iter().enumerate() {
            let date = parse_iso_date(raw).ok_or_else(|| SchedulerError::InvalidDay {
                index,
                value: raw.clone(),
            })?;
            days.insert(date);
        }
        let start = parse_hhmm("start", &settings.hours.start)?;
        let end = parse_hhmm("end", &settings.hours.end)?;
        if start >= end {
            return Err(SchedulerError::InvalidHours {
                start: settings.hours.start.clone(),
                end: settings.hours.end.clone(),
            });
        }
        Ok(Self {
            days,
            start,
            end,
            timezone: settings.timezone.clone(),
        })
    }

    /// Legacy active check: local date in days and `start <= time <= end`.
    pub fn is_active_local(&self, local: LocalDateTime) -> bool {
        self.days.contains(&local.date) && self.start <= local.time && local.time <= self.end
    }

    /// Resolve `moment` through `clock`, then apply [`Self::is_active_local`].
    pub fn is_active_with_clock(
        &self,
        moment: DateTime<Utc>,
        clock: &dyn MeetingClock,
    ) -> Result<bool, SchedulerError> {
        let local = clock.local_datetime(&self.timezone, moment)?;
        Ok(self.is_active_local(local))
    }

    pub fn timezone(&self) -> &str {
        &self.timezone
    }

    pub fn days(&self) -> impl Iterator<Item = NaiveDate> + '_ {
        self.days.iter().copied()
    }

    pub fn start(&self) -> NaiveTime {
        self.start
    }

    pub fn end(&self) -> NaiveTime {
        self.end
    }
}

/// Check whether the meeting is active at `local` using caller-supplied local
/// date/time (works for any timezone name, including IANA zones).
pub fn meeting_is_active_local(
    settings: &MeetingSettings,
    local: LocalDateTime,
) -> Result<bool, SchedulerError> {
    Ok(MeetingWindow::from_settings(settings)?.is_active_local(local))
}

/// Check whether the meeting is active at `moment` using `clock` for timezone
/// resolution.
pub fn meeting_is_active_with_clock(
    settings: &MeetingSettings,
    moment: DateTime<Utc>,
    clock: &dyn MeetingClock,
) -> Result<bool, SchedulerError> {
    MeetingWindow::from_settings(settings)?.is_active_with_clock(moment, clock)
}

/// Check whether the meeting is active at `moment` with a caller-provided
/// resolved fixed offset.
pub fn meeting_is_active_with_offset(
    settings: &MeetingSettings,
    moment: DateTime<Utc>,
    offset: FixedOffset,
) -> Result<bool, SchedulerError> {
    meeting_is_active_with_clock(settings, moment, &OffsetClock::new(offset))
}

/// Legacy [`meeting_is_active`] using the default [`FixedOffsetClock`].
///
/// Only UTC and fixed-offset timezone names resolve; IANA zone names return
/// [`SchedulerError::UnresolvedTimezone`] (use [`meeting_is_active_with_clock`]
/// or [`meeting_is_active_local`]).
pub fn meeting_is_active(
    settings: &MeetingSettings,
    moment: DateTime<Utc>,
) -> Result<bool, SchedulerError> {
    meeting_is_active_with_clock(settings, moment, &FixedOffsetClock)
}

/// Poll mode reported alongside the current interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PollMode {
    Meeting,
    Idle,
}

impl PollMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Meeting => "meeting",
            Self::Idle => "idle",
        }
    }
}

impl fmt::Display for PollMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Poll mode for an active/inactive meeting-window decision.
pub const fn poll_mode(active: bool) -> PollMode {
    if active {
        PollMode::Meeting
    } else {
        PollMode::Idle
    }
}

/// Legacy meeting-vs-idle interval selection.
pub fn current_interval_s(poll: &PollSettings, active: bool) -> i64 {
    if active {
        poll.meeting_interval_s
    } else {
        poll.idle_interval_s
    }
}

/// Legacy interval plus its mode tag (`"meeting"` / `"idle"`).
pub fn current_interval_with_mode(poll: &PollSettings, active: bool) -> (i64, PollMode) {
    (current_interval_s(poll, active), poll_mode(active))
}

/// Independent mail polling interval.
pub fn mail_interval_s(poll: &PollSettings) -> i64 {
    poll.mail_interval_s
}

/// Validate poll settings defensively (config validation normally guarantees
/// these bounds).
pub fn validate_poll(poll: &PollSettings) -> Result<(), SchedulerError> {
    for (field, value) in [
        ("meeting_interval_s", poll.meeting_interval_s),
        ("idle_interval_s", poll.idle_interval_s),
        ("mail_interval_s", poll.mail_interval_s),
        ("backoff_max_s", poll.backoff_max_s),
    ] {
        if value < 1 {
            return Err(SchedulerError::InvalidPoll {
                field,
                message: format!("must be >= 1, got {value}"),
            });
        }
    }
    if !poll.jitter.is_finite() || !(0.0..=1.0).contains(&poll.jitter) {
        return Err(SchedulerError::InvalidPoll {
            field: "jitter",
            message: format!("must be between 0 and 1, got {}", poll.jitter),
        });
    }
    Ok(())
}

/// Source of deterministic signed jitter fractions in `[-1.0, 1.0]`.
///
/// The returned fraction is multiplied by the configured `poll.jitter`
/// amplitude. Values outside the range (and non-finite values) are clamped
/// safely by [`next_interval_s`].
pub trait JitterSource {
    fn fraction(&mut self) -> f64;
}

impl<F> JitterSource for F
where
    F: FnMut() -> f64,
{
    fn fraction(&mut self) -> f64 {
        self()
    }
}

/// No jitter (legacy test `NoJitter`, equivalent to a zero draw).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NoJitter;

impl JitterSource for NoJitter {
    fn fraction(&mut self) -> f64 {
        0.0
    }
}

/// Fixed signed jitter fraction in `[-1.0, 1.0]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FixedJitter {
    fraction: f64,
}

impl FixedJitter {
    pub const fn new(fraction: f64) -> Self {
        Self { fraction }
    }

    pub const fn zero() -> Self {
        Self { fraction: 0.0 }
    }

    pub const fn min() -> Self {
        Self { fraction: -1.0 }
    }

    pub const fn max() -> Self {
        Self { fraction: 1.0 }
    }
}

impl JitterSource for FixedJitter {
    fn fraction(&mut self) -> f64 {
        self.fraction
    }
}

/// Deterministic sequence of jitter fractions (cycles when exhausted).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SequenceJitter {
    values: Vec<f64>,
    index: usize,
}

impl SequenceJitter {
    pub fn new(values: impl IntoIterator<Item = f64>) -> Self {
        Self {
            values: values.into_iter().collect(),
            index: 0,
        }
    }
}

impl JitterSource for SequenceJitter {
    fn fraction(&mut self) -> f64 {
        if self.values.is_empty() {
            return 0.0;
        }
        let value = self.values[self.index % self.values.len()];
        self.index = self.index.wrapping_add(1);
        value
    }
}

/// SplitMix64-based deterministic jitter source with a caller-provided seed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeededJitter {
    state: u64,
}

impl SeededJitter {
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }
}

impl JitterSource for SeededJitter {
    fn fraction(&mut self) -> f64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let unit = (z >> 11) as f64 / ((1_u64 << 53) as f64);
        unit * 2.0 - 1.0
    }
}

fn sanitize_fraction(fraction: f64) -> f64 {
    if !fraction.is_finite() {
        0.0
    } else {
        fraction.clamp(-1.0, 1.0)
    }
}

/// Apply legacy jitter to a base interval: `max(1.0, base * (1 + jitter * fraction))`.
pub fn apply_jitter(base_interval_s: f64, jitter: f64, fraction: f64) -> f64 {
    let fraction = sanitize_fraction(fraction);
    let amplitude = if jitter.is_finite() {
        jitter.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let scaled = base_interval_s * (1.0 + amplitude * fraction);
    if scaled.is_nan() {
        1.0
    } else {
        scaled.max(1.0)
    }
}

/// Legacy exponential backoff: `min(base * 2^min(failures, 16), backoff_max_s)`
/// for `failures > 0`; `base` unchanged otherwise.
pub fn compute_backoff(base_interval_s: i64, failures: i64, backoff_max_s: i64) -> i64 {
    if failures <= 0 {
        return base_interval_s;
    }
    let exponent = failures.min(16) as u32;
    let factor = 1_i64 << exponent;
    base_interval_s.saturating_mul(factor).min(backoff_max_s)
}

/// Compute the legacy jittered interval in seconds.
///
/// `failures > 0` applies [`compute_backoff`] with `poll.backoff_max_s`, then
/// [`apply_jitter`] with `poll.jitter` and the injected source, clamping to at
/// least `1.0` second.
pub fn next_interval_s(
    poll: &PollSettings,
    active: bool,
    failures: i64,
    jitter: &mut dyn JitterSource,
) -> Result<f64, SchedulerError> {
    validate_poll(poll)?;
    let base = current_interval_s(poll, active);
    let with_backoff = compute_backoff(base, failures, poll.backoff_max_s);
    let fraction = jitter.fraction();
    Ok(apply_jitter(with_backoff as f64, poll.jitter, fraction))
}

/// Convert seconds to a saturating [`Duration`] with microsecond resolution.
fn interval_to_duration(interval_s: f64) -> Duration {
    let micros_f = (interval_s * 1_000_000.0).round();
    let micros = if micros_f >= i64::MAX as f64 {
        i64::MAX
    } else {
        micros_f as i64
    };
    Duration::microseconds(micros)
}

/// Compute `now + interval` in UTC with saturating bounds (no panics).
///
/// Intervals below one second, negative and NaN values clamp to one second;
/// positive infinity and values that would overflow `DateTime<Utc>` saturate
/// to [`DateTime::<Utc>::MAX_UTC`]. Fractional seconds are rounded to
/// microseconds, matching legacy Python `timedelta` precision.
pub fn next_due_at(now: DateTime<Utc>, interval_s: f64) -> DateTime<Utc> {
    if interval_s.is_nan() || interval_s < 1.0 {
        return now + Duration::seconds(1);
    }
    if interval_s == f64::INFINITY {
        return DateTime::<Utc>::MAX_UTC;
    }
    let duration = interval_to_duration(interval_s);
    now.checked_add_signed(duration)
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

/// Compute the next sync due time, returning `None` when `poll.auto_sync` is
/// disabled.
pub fn schedule_next_due(
    poll: &PollSettings,
    active: bool,
    failures: i64,
    now: DateTime<Utc>,
    jitter: &mut dyn JitterSource,
) -> Result<Option<DateTime<Utc>>, SchedulerError> {
    validate_poll(poll)?;
    if !poll.auto_sync {
        return Ok(None);
    }
    let interval = next_interval_s(poll, active, failures, jitter)?;
    Ok(Some(next_due_at(now, interval)))
}

/// Compute the independent next mail due time, returning `None` when
/// `poll.auto_sync` is disabled. Mail polling ignores the meeting window but
/// shares exponential backoff/jitter settings.
pub fn schedule_mail_next_due(
    poll: &PollSettings,
    failures: i64,
    now: DateTime<Utc>,
    jitter: &mut dyn JitterSource,
) -> Result<Option<DateTime<Utc>>, SchedulerError> {
    validate_poll(poll)?;
    if !poll.auto_sync {
        return Ok(None);
    }
    let base = compute_backoff(poll.mail_interval_s, failures, poll.backoff_max_s);
    let fraction = jitter.fraction();
    let interval = apply_jitter(base as f64, poll.jitter, fraction);
    Ok(Some(next_due_at(now, interval)))
}

/// Synchronous adaptive polling state machine mirroring legacy
/// `SyncScheduler`.
///
/// No threads, sleeps or wall-clock reads are used: callers inject `now` values
/// (and the [`MeetingClock`] used by [`Self::meeting_active`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedulerDecision {
    /// Initial state: run immediately (legacy scheduler `delay = 0`).
    RunNow,
    /// A future due time is scheduled and has not been reached yet.
    NotDue,
    /// Scheduled due time has been reached.
    Due,
    /// `poll.auto_sync` is disabled; do not schedule automatic runs.
    Disabled,
}

pub struct SyncScheduler {
    source_kind: String,
    endpoint_id: String,
    poll: PollSettings,
    window: MeetingWindow,
    meeting_clock: Box<dyn MeetingClock + Send + Sync>,
    jitter: Box<dyn JitterSource + Send>,
    failures: i64,
    last_attempt_at: Option<DateTime<Utc>>,
    last_success_at: Option<DateTime<Utc>>,
    last_error: Option<String>,
    health: SyncHealth,
    next_due: Option<DateTime<Utc>>,
}

impl fmt::Debug for SyncScheduler {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SyncScheduler")
            .field("source_kind", &self.source_kind)
            .field("endpoint_id", &self.endpoint_id)
            .field("poll", &self.poll)
            .field("window", &self.window)
            .field("failures", &self.failures)
            .field("last_attempt_at", &self.last_attempt_at)
            .field("last_success_at", &self.last_success_at)
            .field("last_error", &self.last_error)
            .field("health", &self.health)
            .field("next_due", &self.next_due)
            .finish()
    }
}

impl SyncScheduler {
    /// Create a scheduler using the fixed-offset clock (UTC/fixed offsets
    /// only) and the supplied jitter source.
    pub fn new<J>(config: &MeetingConfig, jitter: J) -> Result<Self, SchedulerError>
    where
        J: JitterSource + Send + 'static,
    {
        Self::with_clock(config, jitter, FixedOffsetClock)
    }

    /// Create a scheduler with an injected meeting clock and jitter source.
    pub fn with_clock<J, C>(
        config: &MeetingConfig,
        jitter: J,
        meeting_clock: C,
    ) -> Result<Self, SchedulerError>
    where
        J: JitterSource + Send + 'static,
        C: MeetingClock + Send + Sync + 'static,
    {
        validate_poll(&config.poll)?;
        let window = MeetingWindow::from_settings(&config.meeting)?;
        Ok(Self {
            source_kind: config.source.kind.clone(),
            endpoint_id: config.source.endpoint_id(),
            poll: config.poll.clone(),
            window,
            meeting_clock: Box::new(meeting_clock),
            jitter: Box::new(jitter),
            failures: 0,
            last_attempt_at: None,
            last_success_at: None,
            last_error: None,
            health: SyncHealth::Unknown,
            next_due: None,
        })
    }

    /// Resolve whether the meeting is active at `now` using the injected
    /// meeting clock.
    pub fn meeting_active(&self, now: DateTime<Utc>) -> Result<bool, SchedulerError> {
        self.window
            .is_active_with_clock(now, self.meeting_clock.as_ref())
    }

    /// Whether automatic polling is enabled.
    pub const fn auto_sync(&self) -> bool {
        self.poll.auto_sync
    }

    /// Current consecutive failure count.
    pub const fn failure_count(&self) -> i64 {
        self.failures
    }

    pub const fn last_attempt_at(&self) -> Option<DateTime<Utc>> {
        self.last_attempt_at
    }

    pub const fn last_success_at(&self) -> Option<DateTime<Utc>> {
        self.last_success_at
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub const fn health(&self) -> SyncHealth {
        self.health
    }

    /// Current next-due instant (`None` before the first attempt or when
    /// `poll.auto_sync` is disabled).
    pub const fn next_due(&self) -> Option<DateTime<Utc>> {
        self.next_due
    }

    /// Decision for a scheduler tick at `now`.
    ///
    /// Mirrors legacy wiring: a fresh scheduler runs immediately; after an
    /// attempt it is due once `now >= next_due`. Disabled auto-sync never
    /// becomes due.
    pub fn decision(&self, now: DateTime<Utc>) -> SchedulerDecision {
        if !self.poll.auto_sync {
            return SchedulerDecision::Disabled;
        }
        match self.next_due {
            None => SchedulerDecision::RunNow,
            Some(due) if now >= due => SchedulerDecision::Due,
            Some(_) => SchedulerDecision::NotDue,
        }
    }

    /// Legacy boolean form of [`Self::decision`].
    pub fn due(&self, now: DateTime<Utc>) -> bool {
        matches!(
            self.decision(now),
            SchedulerDecision::RunNow | SchedulerDecision::Due
        )
    }

    fn compute_next_due(
        &mut self,
        now: DateTime<Utc>,
        active: bool,
        failures: i64,
    ) -> Result<Option<DateTime<Utc>>, SchedulerError> {
        if !self.poll.auto_sync {
            return Ok(None);
        }
        let interval = next_interval_s(&self.poll, active, failures, self.jitter.as_mut())?;
        Ok(Some(next_due_at(now, interval)))
    }

    /// Record a successful attempt and schedule the next sync.
    ///
    /// Success resets the consecutive failure count and health, updates
    /// `last_attempt_at`/`last_success_at`, clears `last_error`, and computes
    /// the next due time from the current meeting-window `active` state.
    pub fn on_success(
        &mut self,
        now: DateTime<Utc>,
        active: bool,
    ) -> Result<Option<DateTime<Utc>>, SchedulerError> {
        let next_due = self.compute_next_due(now, active, 0)?;
        self.failures = 0;
        self.last_attempt_at = Some(now);
        self.last_success_at = Some(now);
        self.last_error = None;
        self.health = SyncHealth::Ok;
        self.next_due = next_due;
        Ok(next_due)
    }

    /// Record a failed attempt, increment backoff and schedule the next sync.
    ///
    /// `error` is bounded to [`MAX_ERROR_CHARS`] characters. Previous
    /// `last_success_at` is preserved, matching legacy worker semantics.
    pub fn on_failure<E: AsRef<str>>(
        &mut self,
        now: DateTime<Utc>,
        error: E,
        active: bool,
    ) -> Result<Option<DateTime<Utc>>, SchedulerError> {
        let failures = self.failures.saturating_add(1);
        let next_due = self.compute_next_due(now, active, failures)?;
        self.failures = failures;
        self.last_attempt_at = Some(now);
        self.last_error = Some(bound_error(error.as_ref()));
        self.health = SyncHealth::Degraded;
        self.next_due = next_due;
        Ok(next_due)
    }

    /// Persist the latest attempt and next-due time into `sync_state` via the
    /// manifest helpers.
    ///
    /// Uses [`record_sync_attempt`] for health/last-attempt/last-success/error
    /// semantics and [`set_sync_next_due`] for the computed next-due value.
    /// When `poll.auto_sync` is false the stored `next_due_at` is cleared.
    pub fn record_into_store(
        &self,
        connection: &Connection,
    ) -> Result<SyncState, SchedulerStoreError> {
        let attempted_at = self
            .last_attempt_at
            .ok_or(SchedulerStoreError::NoAttemptRecorded)?;
        let error = match self.health {
            SyncHealth::Degraded => Some(self.last_error.as_deref().unwrap_or("sync failed")),
            SyncHealth::Ok => None,
            SyncHealth::Unknown => return Err(SchedulerStoreError::NoAttemptRecorded),
        };
        let mut state = record_sync_attempt(
            connection,
            &self.source_kind,
            &self.endpoint_id,
            attempted_at,
            error,
        )?;
        let next_due = self.next_due.map(format_timestamp);
        set_sync_next_due(
            connection,
            &self.source_kind,
            &self.endpoint_id,
            next_due.as_deref(),
        )?;
        state.next_due_at = next_due;
        Ok(state)
    }
}

fn bound_error(error: &str) -> String {
    error.chars().take(MAX_ERROR_CHARS).collect()
}

fn parse_iso_date(value: &str) -> Option<NaiveDate> {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    if !bytes
        .iter()
        .enumerate()
        .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
    {
        return None;
    }
    let year: i32 = value[0..4].parse().ok()?;
    let month: u32 = value[5..7].parse().ok()?;
    let day: u32 = value[8..10].parse().ok()?;
    if year < 1 {
        return None;
    }
    NaiveDate::from_ymd_opt(year, month, day)
}

fn parse_hhmm(field: &'static str, value: &str) -> Result<NaiveTime, SchedulerError> {
    let invalid = || SchedulerError::InvalidTime {
        field,
        value: value.to_owned(),
    };
    let bytes = value.as_bytes();
    if bytes.len() != 5
        || bytes[2] != b':'
        || !bytes[0].is_ascii_digit()
        || !bytes[1].is_ascii_digit()
        || !bytes[3].is_ascii_digit()
        || !bytes[4].is_ascii_digit()
    {
        return Err(invalid());
    }
    let hour = u32::from(bytes[0] - b'0') * 10 + u32::from(bytes[1] - b'0');
    let minute = u32::from(bytes[3] - b'0') * 10 + u32::from(bytes[4] - b'0');
    if hour > 23 || minute > 59 {
        return Err(invalid());
    }
    NaiveTime::from_hms_opt(hour, minute, 0).ok_or_else(invalid)
}

fn validate_timezone_basics(timezone: &str) -> Result<(), SchedulerError> {
    if timezone.is_empty() {
        return Err(SchedulerError::InvalidTimezone {
            timezone: timezone.to_owned(),
            reason: "must not be empty",
        });
    }
    if timezone.len() > 128 {
        return Err(SchedulerError::InvalidTimezone {
            timezone: timezone.to_owned(),
            reason: "must be at most 128 bytes",
        });
    }
    if timezone.bytes().any(|byte| byte <= 0x1f || byte == 0x7f) {
        return Err(SchedulerError::InvalidTimezone {
            timezone: timezone.to_owned(),
            reason: "must not contain control characters",
        });
    }
    Ok(())
}

fn validate_timezone_name(timezone: &str) -> Result<(), SchedulerError> {
    validate_timezone_basics(timezone)?;
    for segment in timezone.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(SchedulerError::InvalidTimezone {
                timezone: timezone.to_owned(),
                reason: "contains an empty or relative path segment",
            });
        }
        if !segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'+' | b'.' | b'-'))
        {
            return Err(SchedulerError::InvalidTimezone {
                timezone: timezone.to_owned(),
                reason: "contains unsupported characters",
            });
        }
    }
    Ok(())
}

fn parse_signed_offset(timezone: &str, spec: &str) -> Result<(i32, i32), SchedulerError> {
    let invalid = |reason: &'static str| SchedulerError::InvalidTimezone {
        timezone: timezone.to_owned(),
        reason,
    };
    let mut chars = spec.chars();
    let sign = match chars.next() {
        Some('+') => 1,
        Some('-') => -1,
        _ => return Err(invalid("fixed offset must start with '+' or '-'")),
    };
    let body = &spec[1..];
    let (hour_text, minute_text) = if let Some((hours, minutes)) = body.split_once(':') {
        if minutes.len() != 2 || !minutes.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid("offset minutes must be two digits"));
        }
        (hours, minutes)
    } else if body.len() == 4 && body.bytes().all(|byte| byte.is_ascii_digit()) {
        (&body[..2], &body[2..])
    } else if !body.is_empty() && body.len() <= 2 && body.bytes().all(|byte| byte.is_ascii_digit())
    {
        (body, "0")
    } else {
        return Err(invalid("offset must be ±HH, ±HH:MM or ±HHMM"));
    };
    if hour_text.is_empty()
        || !hour_text.bytes().all(|byte| byte.is_ascii_digit())
        || hour_text.len() > 2
    {
        return Err(invalid("offset hours must be one or two digits"));
    }
    let hours: i32 = hour_text
        .parse()
        .map_err(|_| invalid("invalid offset hours"))?;
    let minutes: i32 = minute_text
        .parse()
        .map_err(|_| invalid("invalid offset minutes"))?;
    if minutes > 59 {
        return Err(invalid("offset minutes must be 0..=59"));
    }
    if hours > 14 || (hours == 14 && minutes != 0) {
        return Err(invalid("offset must be between -14:00 and +14:00"));
    }
    Ok((sign, hours * 3600 + minutes * 60))
}

/// Parse UTC/fixed-offset timezone names.
///
/// Returns `Ok(Some(offset))` for supported fixed-offset names, `Ok(None)` for
/// syntactically valid IANA-style names that need caller-provided resolution,
/// and `Err(InvalidTimezone)` for malformed input. See the module docs for the
/// supported formats and `Etc/GMT±N` sign convention.
pub fn parse_fixed_offset_timezone(timezone: &str) -> Result<Option<FixedOffset>, SchedulerError> {
    validate_timezone_basics(timezone)?;
    if matches!(timezone, "UTC" | "Etc/UTC" | "GMT" | "Etc/GMT" | "Z") {
        let offset = FixedOffset::east_opt(0).ok_or(SchedulerError::InvalidTimezone {
            timezone: timezone.to_owned(),
            reason: "zero offset out of range",
        })?;
        return Ok(Some(offset));
    }
    if let Some(spec) = timezone.strip_prefix("Etc/GMT") {
        let (sign, magnitude) = parse_signed_offset(timezone, spec)?;
        // IANA/POSIX Etc/GMT signs are inverted: Etc/GMT+5 is UTC-5.
        let seconds = -sign * magnitude;
        let offset = FixedOffset::east_opt(seconds).ok_or(SchedulerError::InvalidTimezone {
            timezone: timezone.to_owned(),
            reason: "offset out of range",
        })?;
        return Ok(Some(offset));
    }
    for prefix in ["UTC", "GMT"] {
        if let Some(spec) = timezone.strip_prefix(prefix) {
            let (sign, magnitude) = parse_signed_offset(timezone, spec)?;
            let offset =
                FixedOffset::east_opt(sign * magnitude).ok_or(SchedulerError::InvalidTimezone {
                    timezone: timezone.to_owned(),
                    reason: "offset out of range",
                })?;
            return Ok(Some(offset));
        }
    }
    // Syntactically valid IANA-style name; resolution is deferred to the
    // caller-provided MeetingClock seam.
    validate_timezone_name(timezone)?;
    Ok(None)
}
