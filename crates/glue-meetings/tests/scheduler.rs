//! Offline deterministic tests for adaptive Mirko polling and meeting windows
//! (S6-10).

use std::str::FromStr;

use chrono::{DateTime, Duration, FixedOffset, NaiveDate, NaiveTime, Utc};
use glue_meetings::config::{validate_config, Hours, MeetingConfig, MeetingSettings, PollSettings};
use glue_meetings::db::open_mirko_db;
use glue_meetings::manifest::{format_timestamp, load_sync_state, SyncHealth};
use glue_meetings::scheduler::{
    apply_jitter, compute_backoff, current_interval_s, current_interval_with_mode, mail_interval_s,
    meeting_is_active, meeting_is_active_local, meeting_is_active_with_clock,
    meeting_is_active_with_offset, next_due_at, next_interval_s, parse_fixed_offset_timezone,
    poll_mode, schedule_mail_next_due, schedule_next_due, validate_poll, FixedJitter,
    FixedOffsetClock, JitterSource, LocalDateTime, MeetingWindow, NoJitter, OffsetClock, PollMode,
    SchedulerDecision, SchedulerError, SchedulerStoreError, SeededJitter, SequenceJitter,
    SyncScheduler, MAX_ERROR_CHARS,
};
use serde_json::{json, Value};
use tempfile::tempdir;

fn utc(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .expect("valid RFC3339 timestamp")
        .with_timezone(&Utc)
}

fn local(value: &str) -> LocalDateTime {
    LocalDateTime::from_str(value).expect("valid local date/time")
}

fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "expected {expected}, got {actual}"
    );
}

fn config_value(timezone: &str, days: &[&str], start: &str, end: &str) -> Value {
    json!({
        "schema_version": 1,
        "meeting": {
            "id": "SA3#130",
            "title": "SA3#130 Prague",
            "timezone": timezone,
            "days": days,
            "hours": {"start": start, "end": end},
            "tdoc_series_prefix": "S3-26"
        },
        "source": {
            "kind": "local",
            "protocol": "ftp",
            "host": "10.10.10.10",
            "port": 21,
            "base_path": "/Meetings_3GPP_SYNC/SA3",
            "username": "anonymous"
        }
    })
}

fn minimal_config_value() -> Value {
    config_value("UTC", &["2026-10-12", "2026-10-16"], "09:00", "18:00")
}

fn config() -> MeetingConfig {
    validate_config(&minimal_config_value()).expect("valid minimal config")
}

fn settings() -> MeetingSettings {
    config().meeting
}

fn offset_seconds(offset: FixedOffset) -> i32 {
    offset.local_minus_utc()
}

#[test]
fn meeting_window_legacy_boundaries_and_days() {
    let settings = settings();
    // (UTC moment, expected active) for 09:00-18:00 inclusive on configured days.
    let cases = [
        ("2026-10-16T08:59:59Z", false),        // before start
        ("2026-10-16T09:00:00Z", true),         // start inclusive
        ("2026-10-16T10:00:00Z", true),         // inside
        ("2026-10-16T17:59:59Z", true),         // inside end minute
        ("2026-10-16T18:00:00Z", true),         // end inclusive
        ("2026-10-16T18:00:00.000001Z", false), // past legacy microsecond end
        ("2026-10-17T10:00:00Z", false),        // configured day inactive
        ("2026-10-12T09:00:00Z", true),         // first configured day start
        ("2026-10-12T18:00:00Z", true),         // first configured day end
        ("2026-10-11T10:00:00Z", false),        // wrong day inside hours
        ("2026-10-18T10:00:00Z", false),        // wrong day after hours
    ];
    for (moment, expected) in cases {
        assert_eq!(
            meeting_is_active(&settings, utc(moment)),
            Ok(expected),
            "moment {moment}"
        );
    }

    // Local seam does not need timezone resolution and matches the same rules.
    let local_cases = [
        ("2026-10-16T08:59:59", false),
        ("2026-10-16T09:00:00", true),
        ("2026-10-16T18:00:00", true),
        ("2026-10-16T18:00:01", false),
        ("2026-10-17T12:00:00", false),
    ];
    for (value, expected) in local_cases {
        assert_eq!(
            meeting_is_active_local(&settings, local(value)),
            Ok(expected),
            "local {value}"
        );
    }
}

#[test]
fn meeting_window_iana_timezone_requires_resolved_clock_or_offset() {
    let mut settings = settings();
    settings.timezone = "Europe/Prague".to_owned();
    settings.days = vec!["2026-10-16".to_owned()];

    // IANA zone names are not silently treated as UTC.
    assert_eq!(
        meeting_is_active(&settings, utc("2026-10-16T07:00:00Z")),
        Err(SchedulerError::UnresolvedTimezone {
            timezone: "Europe/Prague".to_owned()
        })
    );

    // Local date/time seam works without tzdb.
    assert_eq!(
        meeting_is_active_local(&settings, local("2026-10-16T09:00:00")),
        Ok(true)
    );
    assert_eq!(
        meeting_is_active_local(&settings, local("2026-10-16T08:59:59")),
        Ok(false)
    );

    // Caller-resolved fixed offsets: 2026-10-16 Prague is UTC+2 (CEST).
    let offset = FixedOffset::east_opt(2 * 3600).expect("valid offset");
    assert_eq!(
        meeting_is_active_with_offset(&settings, utc("2026-10-16T06:59:59Z"), offset),
        Ok(false)
    );
    assert_eq!(
        meeting_is_active_with_offset(&settings, utc("2026-10-16T07:00:00Z"), offset),
        Ok(true)
    );
    assert_eq!(
        meeting_is_active_with_offset(&settings, utc("2026-10-16T16:00:00Z"), offset),
        Ok(true)
    );
    assert_eq!(
        meeting_is_active_with_offset(&settings, utc("2026-10-16T16:00:01Z"), offset),
        Ok(false)
    );

    // Injected clock seam (here a caller-provided fixed offset).
    let clock = OffsetClock::from_seconds(2 * 3600).expect("valid offset clock");
    assert_eq!(
        meeting_is_active_with_clock(&settings, utc("2026-10-16T07:00:00Z"), &clock),
        Ok(true)
    );
    assert_eq!(
        meeting_is_active_with_clock(&settings, utc("2026-10-16T17:00:00Z"), &clock),
        Ok(false)
    );

    // A custom closure clock can resolve arbitrary IANA offsets.
    let closure_clock = |_timezone: &str, _moment: DateTime<Utc>| {
        Ok(LocalDateTime::new(
            NaiveDate::from_ymd_opt(2026, 10, 16).expect("date"),
            NaiveTime::from_hms_opt(12, 0, 0).expect("time"),
        ))
    };
    assert_eq!(
        meeting_is_active_with_clock(&settings, utc("2026-10-16T00:00:00Z"), &closure_clock),
        Ok(true)
    );
}

#[test]
fn fixed_offset_timezone_names_and_utc() {
    let zero = parse_fixed_offset_timezone("UTC").expect("UTC");
    assert_eq!(offset_seconds(zero.expect("fixed")), 0);
    for name in ["Etc/UTC", "GMT", "Etc/GMT", "Z"] {
        let parsed = parse_fixed_offset_timezone(name)
            .unwrap_or_else(|error| panic!("{name}: {error}"))
            .expect("fixed offset");
        assert_eq!(offset_seconds(parsed), 0, "{name}");
    }

    let cases = [
        ("UTC+2", 2 * 3600),
        ("UTC-05:30", -(5 * 3600 + 30 * 60)),
        ("UTC+02:00", 2 * 3600),
        ("UTC+0530", 5 * 3600 + 30 * 60),
        ("GMT+2", 2 * 3600),
        ("GMT-5", -5 * 3600),
        ("Etc/GMT+5", -5 * 3600), // IANA/POSIX inverted sign
        ("Etc/GMT-5", 5 * 3600),
        ("Etc/GMT+0", 0),
        ("Etc/GMT+14", -14 * 3600),
        ("Etc/GMT-14", 14 * 3600),
    ];
    for (name, expected) in cases {
        let parsed = parse_fixed_offset_timezone(name)
            .unwrap_or_else(|error| panic!("{name}: {error}"))
            .unwrap_or_else(|| panic!("{name}: expected fixed offset"));
        assert_eq!(offset_seconds(parsed), expected, "{name}");
    }

    for name in ["Europe/Prague", "America/Argentina/Buenos_Aires"] {
        assert_eq!(
            parse_fixed_offset_timezone(name).expect("valid name"),
            None,
            "{name}"
        );
    }

    for name in [
        "",
        "Europe//Prague",
        "../UTC",
        "Mars Olympus",
        "UTC+",
        "UTC+15",
        "UTC+14:30",
        "UTC+2:5",
        "UTC+abc",
        "Etc/GMT+99",
    ] {
        assert!(
            matches!(
                parse_fixed_offset_timezone(name),
                Err(SchedulerError::InvalidTimezone { .. })
            ),
            "{name:?} should be invalid"
        );
    }
}

#[test]
fn fixed_offset_clock_active_windows_and_etc_gmt_signs() {
    let mut settings = settings();
    settings.timezone = "Etc/GMT+5".to_owned(); // UTC-5
    let cases = [
        ("2026-10-16T13:59:59Z", false), // 08:59:59 local
        ("2026-10-16T14:00:00Z", true),  // 09:00 local
        ("2026-10-16T23:00:00Z", true),  // 18:00 local end inclusive
        ("2026-10-16T23:00:01Z", false), // 18:00:01 local
    ];
    for (moment, expected) in cases {
        assert_eq!(
            meeting_is_active_with_clock(&settings, utc(moment), &FixedOffsetClock),
            Ok(expected),
            "{moment}"
        );
    }

    settings.timezone = "Etc/GMT-5".to_owned(); // UTC+5
    let cases = [
        ("2026-10-16T03:59:59Z", false), // 08:59:59 local
        ("2026-10-16T04:00:00Z", true),  // 09:00 local
        ("2026-10-16T13:00:00Z", true),  // 18:00 local end inclusive
        ("2026-10-16T13:00:01Z", false), // 18:00:01 local
    ];
    for (moment, expected) in cases {
        assert_eq!(
            meeting_is_active_with_clock(&settings, utc(moment), &FixedOffsetClock),
            Ok(expected),
            "{moment}"
        );
    }

    settings.timezone = "UTC+2".to_owned();
    assert_eq!(
        meeting_is_active(&settings, utc("2026-10-16T07:00:00Z")),
        Ok(true)
    );
    assert_eq!(
        meeting_is_active(&settings, utc("2026-10-16T16:00:00Z")),
        Ok(true)
    );
    assert_eq!(
        meeting_is_active(&settings, utc("2026-10-16T16:00:01Z")),
        Ok(false)
    );
}

#[test]
fn meeting_window_validation_and_empty_days() {
    let mut settings = settings();
    settings.days = Vec::new();
    assert_eq!(
        meeting_is_active(&settings, utc("2026-10-16T10:00:00Z")),
        Ok(false)
    );
    assert_eq!(
        meeting_is_active_local(&settings, local("2026-10-16T10:00:00")),
        Ok(false)
    );
    assert_eq!(
        MeetingWindow::from_settings(&settings)
            .map(|window| window.is_active_local(local("2026-10-16T10:00:00"))),
        Ok(false)
    );

    let mut settings = self::settings();
    settings.days = vec!["2026-10-12".to_owned(), "not-a-date".to_owned()];
    assert_eq!(
        meeting_is_active(&settings, utc("2026-10-16T10:00:00Z")),
        Err(SchedulerError::InvalidDay {
            index: 1,
            value: "not-a-date".to_owned()
        })
    );

    for (start, end, field, value) in [
        ("9:00", "18:00", "start", "9:00"),
        ("09:60", "18:00", "start", "09:60"),
        ("09:00", "24:00", "end", "24:00"),
    ] {
        let mut settings = self::settings();
        settings.hours = Hours {
            start: start.to_owned(),
            end: end.to_owned(),
        };
        match meeting_is_active_local(&settings, local("2026-10-16T10:00:00")) {
            Err(SchedulerError::InvalidTime {
                field: actual_field,
                value: actual,
            }) => {
                assert_eq!(actual_field, field, "start={start}, end={end}");
                assert_eq!(actual, value, "start={start}, end={end}");
            }
            other => panic!("expected InvalidTime, got {other:?}"),
        }
    }

    for (start, end) in [("18:00", "09:00"), ("09:00", "09:00")] {
        let mut settings = self::settings();
        settings.hours = Hours {
            start: start.to_owned(),
            end: end.to_owned(),
        };
        assert_eq!(
            meeting_is_active_local(&settings, local("2026-10-16T10:00:00")),
            Err(SchedulerError::InvalidHours {
                start: start.to_owned(),
                end: end.to_owned()
            })
        );
    }

    let mut settings = self::settings();
    settings.timezone = "Europe//Prague".to_owned();
    assert!(matches!(
        meeting_is_active_local(&settings, local("2026-10-16T10:00:00")),
        Err(SchedulerError::InvalidTimezone { .. })
    ));

    assert_eq!(
        LocalDateTime::from_str("not-a-time"),
        Err(SchedulerError::InvalidLocalDateTime {
            value: "not-a-time".to_owned()
        })
    );
    assert_eq!(
        local("2026-10-16T10:00:00.500").to_naive().time(),
        NaiveTime::from_hms_milli_opt(10, 0, 0, 500).expect("time")
    );
}

#[test]
fn intervals_and_mail_interval_legacy_defaults() {
    let poll = PollSettings::default();
    assert_eq!(current_interval_s(&poll, true), 45);
    assert_eq!(current_interval_s(&poll, false), 600);
    assert_eq!(
        current_interval_with_mode(&poll, true),
        (45, PollMode::Meeting)
    );
    assert_eq!(
        current_interval_with_mode(&poll, false),
        (600, PollMode::Idle)
    );
    assert_eq!(poll_mode(true), PollMode::Meeting);
    assert_eq!(poll_mode(false), PollMode::Idle);
    assert_eq!(poll_mode(true).as_str(), "meeting");
    assert_eq!(poll_mode(false).as_str(), "idle");
    assert_eq!(mail_interval_s(&poll), 120);

    let custom = PollSettings {
        auto_sync: true,
        meeting_interval_s: 30,
        idle_interval_s: 90,
        mail_interval_s: 60,
        backoff_max_s: 120,
        jitter: 0.1,
    };
    assert_eq!(current_interval_s(&custom, true), 30);
    assert_eq!(current_interval_s(&custom, false), 90);
    assert_eq!(mail_interval_s(&custom), 60);
}

#[test]
fn exponential_backoff_matches_legacy_table_and_saturates() {
    let cases = [
        (45, 0, 900, 45),
        (45, -2, 900, 45),
        (45, 1, 900, 90),
        (45, 2, 900, 180),
        (45, 3, 900, 360),
        (45, 4, 900, 720),
        (45, 5, 900, 900),
        (45, 10, 900, 900),
        (45, i64::MAX, 900, 900),
        (600, 1, 900, 900), // idle 600 * 2 capped at 900
        (30, 2, 500, 120),
        (30, 5, 500, 500),
        (1, 1, 1, 1),
        (45, 16, 100_000_000, 2_949_120), // 2^16 cap on exponent
        (45, 17, 100_000_000, 2_949_120),
        (i64::MAX, 10, i64::MAX, i64::MAX), // saturating multiplication
    ];
    for (base, failures, cap, expected) in cases {
        assert_eq!(
            compute_backoff(base, failures, cap),
            expected,
            "base={base}, failures={failures}, cap={cap}"
        );
    }
}

#[test]
fn next_interval_jitter_and_backoff_table() {
    let default_poll = PollSettings::default();
    let mut no_jitter = NoJitter;
    let cases = [
        (true, 0, 45.0),
        (false, 0, 600.0),
        (true, 2, 180.0),
        (true, 10, 900.0),
        (false, 1, 900.0),
    ];
    for (active, failures, expected) in cases {
        let actual =
            next_interval_s(&default_poll, active, failures, &mut no_jitter).expect("interval");
        assert_close(actual, expected);
    }
    assert_eq!(no_jitter.fraction(), 0.0);

    let jitter_cases = [
        (true, 0, 1.0, 54.0),  // +20% of 45
        (true, 0, -1.0, 36.0), // -20% of 45
        (true, 0, 0.5, 49.5),  // +10% of 45
        (true, 0, 0.0, 45.0),
        (true, 5, 1.0, 1080.0),    // cap applied before jitter: 900 * 1.2
        (true, 5, -1.0, 720.0),    // cap applied before jitter: 900 * 0.8
        (true, 0, 2.0, 54.0),      // fraction clamped to +1
        (true, 0, -2.0, 36.0),     // fraction clamped to -1
        (true, 0, f64::NAN, 45.0), // non-finite fraction -> no jitter
    ];
    for (active, failures, fraction, expected) in jitter_cases {
        let mut source = FixedJitter::new(fraction);
        let actual = next_interval_s(&default_poll, active, failures, &mut source)
            .expect("jittered interval");
        assert_close(actual, expected);
    }

    let zero_jitter = PollSettings {
        jitter: 0.0,
        ..PollSettings::default()
    };
    assert_close(
        next_interval_s(&zero_jitter, true, 0, &mut FixedJitter::max()).expect("zero jitter"),
        45.0,
    );

    let full_jitter = PollSettings {
        jitter: 1.0,
        ..PollSettings::default()
    };
    // 45 * (1 - 1) = 0 -> legacy max(1.0, ...) clamp.
    assert_close(
        next_interval_s(&full_jitter, true, 0, &mut FixedJitter::min()).expect("full jitter"),
        1.0,
    );
    assert_close(
        next_interval_s(&full_jitter, true, 0, &mut FixedJitter::max()).expect("full jitter"),
        90.0,
    );

    let one_second = PollSettings {
        meeting_interval_s: 1,
        jitter: 0.2,
        ..PollSettings::default()
    };
    // 1 * 0.8 = 0.8 -> clamped to 1.0.
    assert_close(
        next_interval_s(&one_second, true, 0, &mut FixedJitter::min()).expect("clamp"),
        1.0,
    );

    // Sequence source is deterministic and cycles.
    let mut sequence = SequenceJitter::new([0.0, 1.0, -1.0, 0.5]);
    assert_close(
        next_interval_s(&default_poll, true, 0, &mut sequence).expect("seq"),
        45.0,
    );
    assert_close(
        next_interval_s(&default_poll, true, 0, &mut sequence).expect("seq"),
        54.0,
    );
    assert_close(
        next_interval_s(&default_poll, true, 0, &mut sequence).expect("seq"),
        36.0,
    );
    assert_close(
        next_interval_s(&default_poll, true, 0, &mut sequence).expect("seq"),
        49.5,
    );
    assert_close(
        next_interval_s(&default_poll, true, 0, &mut sequence).expect("seq"),
        45.0,
    );

    // Seeded RNG is reproducible and bounded by ±jitter.
    let mut first = SeededJitter::new(42);
    let mut second = SeededJitter::new(42);
    let mut other_seed = SeededJitter::new(43);
    let mut differing = false;
    for _ in 0..8 {
        let a = first.fraction();
        let b = second.fraction();
        let c = other_seed.fraction();
        assert_eq!(a, b);
        assert!((-1.0..=1.0).contains(&a));
        if a != c {
            differing = true;
        }
        let mut source = FixedJitter::new(a);
        let interval = next_interval_s(&default_poll, true, 0, &mut source).expect("seeded");
        assert!((36.0 - 1e-9..=54.0 + 1e-9).contains(&interval));
    }
    assert!(differing, "different seeds should diverge");

    assert_close(apply_jitter(45.0, 0.2, 1.0), 54.0);
    assert_close(apply_jitter(45.0, 0.2, -1.0), 36.0);
    assert_eq!(apply_jitter(45.0, f64::NAN, 1.0), 45.0);
}

#[test]
fn poll_validation_returns_typed_errors() {
    assert_eq!(validate_poll(&PollSettings::default()), Ok(()));
    let invalid_cases: Vec<(PollSettings, &str)> = vec![
        (
            PollSettings {
                meeting_interval_s: 0,
                ..PollSettings::default()
            },
            "meeting_interval_s",
        ),
        (
            PollSettings {
                idle_interval_s: 0,
                ..PollSettings::default()
            },
            "idle_interval_s",
        ),
        (
            PollSettings {
                mail_interval_s: 0,
                ..PollSettings::default()
            },
            "mail_interval_s",
        ),
        (
            PollSettings {
                backoff_max_s: 0,
                ..PollSettings::default()
            },
            "backoff_max_s",
        ),
        (
            PollSettings {
                jitter: -0.1,
                ..PollSettings::default()
            },
            "jitter",
        ),
        (
            PollSettings {
                jitter: 1.1,
                ..PollSettings::default()
            },
            "jitter",
        ),
        (
            PollSettings {
                jitter: f64::NAN,
                ..PollSettings::default()
            },
            "jitter",
        ),
        (
            PollSettings {
                jitter: f64::INFINITY,
                ..PollSettings::default()
            },
            "jitter",
        ),
    ];
    for (poll, expected_field) in invalid_cases {
        let error = validate_poll(&poll).expect_err("invalid poll");
        assert!(
            matches!(error, SchedulerError::InvalidPoll { field, .. } if field == expected_field),
            "expected field {expected_field}, got {error:?}"
        );
        let mut jitter = NoJitter;
        assert!(matches!(
            next_interval_s(&poll, true, 0, &mut jitter),
            Err(SchedulerError::InvalidPoll { .. })
        ));
        assert!(matches!(
            schedule_next_due(&poll, true, 0, utc("2026-10-16T10:00:00Z"), &mut jitter),
            Err(SchedulerError::InvalidPoll { .. })
        ));
        assert!(matches!(
            schedule_mail_next_due(&poll, 0, utc("2026-10-16T10:00:00Z"), &mut jitter),
            Err(SchedulerError::InvalidPoll { .. })
        ));
    }
}

#[test]
fn next_due_clamps_rounds_and_formats() {
    let now = utc("2026-10-16T10:00:00Z");
    assert_eq!(next_due_at(now, 45.0), utc("2026-10-16T10:00:45Z"));
    assert_eq!(next_due_at(now, 90.0), utc("2026-10-16T10:01:30Z"));
    assert_eq!(next_due_at(now, 1.25), utc("2026-10-16T10:00:01.250Z"));
    assert_eq!(next_due_at(now, 0.0), utc("2026-10-16T10:00:01Z"));
    assert_eq!(next_due_at(now, -5.0), utc("2026-10-16T10:00:01Z"));
    assert_eq!(next_due_at(now, 0.5), utc("2026-10-16T10:00:01Z"));
    assert_eq!(next_due_at(now, f64::NAN), utc("2026-10-16T10:00:01Z"));
    assert_eq!(
        next_due_at(now, f64::NEG_INFINITY),
        utc("2026-10-16T10:00:01Z")
    );
    assert_eq!(next_due_at(now, f64::INFINITY), DateTime::<Utc>::MAX_UTC);
    assert_eq!(next_due_at(now, 1e300), DateTime::<Utc>::MAX_UTC);
    assert_eq!(
        next_due_at(now, 1.000_000_6),
        now + Duration::seconds(1) + Duration::microseconds(1)
    );
    assert_eq!(
        format_timestamp(next_due_at(now, 45.0)),
        "2026-10-16T10:00:45.000Z"
    );
}

#[test]
fn auto_sync_gates_sync_and_mail_next_due() {
    let now = utc("2026-10-16T10:00:00Z");
    let poll = PollSettings::default();
    let mut jitter = NoJitter;

    assert_eq!(
        schedule_next_due(&poll, true, 0, now, &mut jitter).expect("sync due"),
        Some(utc("2026-10-16T10:00:45Z"))
    );
    assert_eq!(
        schedule_next_due(&poll, false, 0, now, &mut jitter).expect("idle due"),
        Some(utc("2026-10-16T10:10:00Z"))
    );
    assert_eq!(
        schedule_next_due(&poll, true, 2, now, &mut jitter).expect("backoff due"),
        Some(utc("2026-10-16T10:03:00Z"))
    );
    assert_eq!(
        schedule_mail_next_due(&poll, 0, now, &mut jitter).expect("mail due"),
        Some(utc("2026-10-16T10:02:00Z"))
    );
    assert_eq!(
        schedule_mail_next_due(&poll, 1, now, &mut jitter).expect("mail backoff"),
        Some(utc("2026-10-16T10:04:00Z"))
    );
    assert_eq!(
        schedule_mail_next_due(&poll, 5, now, &mut jitter).expect("mail cap"),
        Some(utc("2026-10-16T10:15:00Z"))
    );

    let mut half = FixedJitter::new(0.5);
    assert_eq!(
        schedule_mail_next_due(&poll, 0, now, &mut half).expect("mail jitter"),
        Some(utc("2026-10-16T10:02:12Z"))
    );

    let disabled = PollSettings {
        auto_sync: false,
        ..PollSettings::default()
    };
    assert_eq!(
        schedule_next_due(&disabled, true, 0, now, &mut jitter).expect("disabled sync"),
        None
    );
    assert_eq!(
        schedule_mail_next_due(&disabled, 0, now, &mut jitter).expect("disabled mail"),
        None
    );
}

#[test]
fn scheduler_initial_state_and_success_transitions() {
    let config = config();
    let now = utc("2026-10-16T10:00:00Z");
    let mut scheduler = SyncScheduler::new(&config, NoJitter).expect("scheduler");

    assert_eq!(scheduler.health(), SyncHealth::Unknown);
    assert_eq!(scheduler.failure_count(), 0);
    assert_eq!(scheduler.last_attempt_at(), None);
    assert_eq!(scheduler.last_success_at(), None);
    assert_eq!(scheduler.last_error(), None);
    assert_eq!(scheduler.next_due(), None);
    assert!(scheduler.auto_sync());
    assert_eq!(scheduler.meeting_active(now), Ok(true));
    assert_eq!(
        scheduler.meeting_active(utc("2026-10-17T10:00:00Z")),
        Ok(false)
    );
    assert_eq!(scheduler.decision(now), SchedulerDecision::RunNow);
    assert!(scheduler.due(now));

    let due = scheduler.on_success(now, true).expect("success");
    assert_eq!(due, Some(utc("2026-10-16T10:00:45Z")));
    assert_eq!(scheduler.next_due(), due);
    assert_eq!(scheduler.failure_count(), 0);
    assert_eq!(scheduler.health(), SyncHealth::Ok);
    assert_eq!(scheduler.last_attempt_at(), Some(now));
    assert_eq!(scheduler.last_success_at(), Some(now));
    assert_eq!(scheduler.last_error(), None);
    assert_eq!(scheduler.decision(now), SchedulerDecision::NotDue);
    assert_eq!(
        scheduler.decision(utc("2026-10-16T10:00:44Z")),
        SchedulerDecision::NotDue
    );
    assert_eq!(
        scheduler.decision(utc("2026-10-16T10:00:45Z")),
        SchedulerDecision::Due
    );
    assert!(!scheduler.due(now));
    assert!(scheduler.due(utc("2026-10-16T10:00:45Z")));

    // Idle window uses idle_interval_s (600).
    let mut idle = SyncScheduler::new(&config, NoJitter).expect("scheduler");
    let due = idle.on_success(now, false).expect("idle success");
    assert_eq!(due, Some(utc("2026-10-16T10:10:00Z")));
}

#[test]
fn scheduler_failure_backoff_caps_and_success_resets() {
    let config = config();
    let mut scheduler = SyncScheduler::new(&config, NoJitter).expect("scheduler");
    let t0 = utc("2026-10-16T10:00:00Z");
    scheduler.on_success(t0, true).expect("initial success");

    // failures=1 -> 90s; 2 -> 180s; 3 -> 360s; 4 -> 720s; 5+ -> 900s cap.
    let expected = [
        (1, "2026-10-16T10:02:15Z"),
        (2, "2026-10-16T10:05:15Z"),
        (3, "2026-10-16T10:11:15Z"),
        (4, "2026-10-16T10:23:15Z"),
        (5, "2026-10-16T10:38:15Z"),
        (6, "2026-10-16T10:53:15Z"),
    ];
    let mut now = utc("2026-10-16T10:00:45Z");
    for (failure_count, expected_due) in expected {
        let error_text = format!("boom-{failure_count}");
        let due = scheduler
            .on_failure(now, error_text.as_str(), true)
            .expect("failure");
        assert_eq!(scheduler.failure_count(), failure_count);
        assert_eq!(scheduler.health(), SyncHealth::Degraded);
        assert_eq!(scheduler.last_error(), Some(error_text.as_str()));
        assert_eq!(scheduler.last_attempt_at(), Some(now));
        assert_eq!(scheduler.last_success_at(), Some(t0));
        assert_eq!(due, Some(utc(expected_due)));
        assert_eq!(scheduler.next_due(), due);
        now = due.expect("next due");
    }

    // Success resets failure count, error and health, and returns to meeting interval.
    let recovered_at = utc("2026-10-16T11:00:00Z");
    let due = scheduler.on_success(recovered_at, true).expect("recovery");
    assert_eq!(scheduler.failure_count(), 0);
    assert_eq!(scheduler.health(), SyncHealth::Ok);
    assert_eq!(scheduler.last_error(), None);
    assert_eq!(scheduler.last_attempt_at(), Some(recovered_at));
    assert_eq!(scheduler.last_success_at(), Some(recovered_at));
    assert_eq!(due, Some(utc("2026-10-16T11:00:45Z")));

    // An idle failure immediately backs off from 600 * 2, capped at 900.
    let mut idle = SyncScheduler::new(&config, NoJitter).expect("scheduler");
    let due = idle.on_failure(t0, "offline", false).expect("idle failure");
    assert_eq!(due, Some(utc("2026-10-16T10:15:00Z")));
    assert_eq!(idle.failure_count(), 1);
}

#[test]
fn scheduler_applies_jitter_and_bounds_errors() {
    let config = config();
    let mut scheduler = SyncScheduler::new(&config, FixedJitter::new(1.0)).expect("scheduler");
    let now = utc("2026-10-16T10:00:00Z");
    let due = scheduler.on_success(now, true).expect("success");
    assert_eq!(
        format_timestamp(due.expect("due")),
        "2026-10-16T10:00:54.000Z"
    );

    let long_error = "é".repeat(MAX_ERROR_CHARS + 500);
    let failure_at = utc("2026-10-16T10:00:54Z");
    let due = scheduler
        .on_failure(failure_at, &long_error, true)
        .expect("failure");
    let stored = scheduler.last_error().expect("bounded error");
    assert_eq!(stored.chars().count(), MAX_ERROR_CHARS);
    assert!(long_error.starts_with(stored));
    // 90 * 1.2 = 108 seconds.
    assert_eq!(
        format_timestamp(due.expect("due")),
        "2026-10-16T10:02:42.000Z"
    );
}

#[test]
fn scheduler_auto_sync_disabled_has_no_next_due() {
    let mut value = minimal_config_value();
    value["poll"] = json!({"auto_sync": false});
    let config = validate_config(&value).expect("valid config");
    let now = utc("2026-10-16T10:00:00Z");
    let mut scheduler = SyncScheduler::new(&config, NoJitter).expect("scheduler");

    assert!(!scheduler.auto_sync());
    assert_eq!(scheduler.decision(now), SchedulerDecision::Disabled);
    assert!(!scheduler.due(now));

    assert_eq!(
        scheduler.on_success(now, true).expect("disabled success"),
        None
    );
    assert_eq!(scheduler.next_due(), None);
    assert_eq!(scheduler.health(), SyncHealth::Ok);
    assert_eq!(scheduler.last_attempt_at(), Some(now));

    assert_eq!(
        scheduler
            .on_failure(now + Duration::seconds(1), "boom", true)
            .expect("disabled failure"),
        None
    );
    assert_eq!(scheduler.next_due(), None);
    assert_eq!(scheduler.failure_count(), 1);
    assert_eq!(scheduler.health(), SyncHealth::Degraded);
    assert_eq!(scheduler.last_error(), Some("boom"));
    assert!(!scheduler.due(now + Duration::seconds(3600)));
}

#[test]
fn scheduler_records_sync_state_and_next_due_in_temp_db() {
    let dir = tempdir().expect("tempdir");
    let db = open_mirko_db(dir.path().join("mirko.sqlite")).expect("open db");
    let conn = db.connect().expect("connect");
    let config = config();
    let endpoint = config.source.endpoint_id();
    let source_kind = config.source.kind.as_str();

    let mut scheduler = SyncScheduler::new(&config, NoJitter).expect("scheduler");
    assert!(matches!(
        scheduler.record_into_store(&conn),
        Err(SchedulerStoreError::NoAttemptRecorded)
    ));

    let t0 = utc("2026-10-16T10:00:00Z");
    scheduler.on_success(t0, true).expect("success");
    let state = scheduler.record_into_store(&conn).expect("record success");
    assert_eq!(
        load_sync_state(&conn, source_kind, &endpoint).expect("load"),
        Some(state.clone())
    );
    assert_eq!(state.health, SyncHealth::Ok);
    assert_eq!(
        state.last_attempt_at.as_deref(),
        Some("2026-10-16T10:00:00.000Z")
    );
    assert_eq!(
        state.last_success_at.as_deref(),
        Some("2026-10-16T10:00:00.000Z")
    );
    assert_eq!(state.last_error, None);
    assert_eq!(
        state.next_due_at.as_deref(),
        Some("2026-10-16T10:00:45.000Z")
    );

    let t1 = utc("2026-10-16T10:00:45Z");
    scheduler
        .on_failure(t1, "connection refused", true)
        .expect("failure");
    let state = scheduler.record_into_store(&conn).expect("record failure");
    assert_eq!(
        load_sync_state(&conn, source_kind, &endpoint).expect("load"),
        Some(state.clone())
    );
    assert_eq!(state.health, SyncHealth::Degraded);
    assert_eq!(
        state.last_attempt_at.as_deref(),
        Some("2026-10-16T10:00:45.000Z")
    );
    assert_eq!(
        state.last_success_at.as_deref(),
        Some("2026-10-16T10:00:00.000Z")
    );
    assert_eq!(state.last_error.as_deref(), Some("connection refused"));
    assert_eq!(
        state.next_due_at.as_deref(),
        Some("2026-10-16T10:02:15.000Z")
    );

    let t2 = utc("2026-10-16T10:05:00Z");
    scheduler.on_success(t2, true).expect("recovery");
    let state = scheduler.record_into_store(&conn).expect("record recovery");
    assert_eq!(state.health, SyncHealth::Ok);
    assert_eq!(state.last_error, None);
    assert_eq!(
        state.last_attempt_at.as_deref(),
        Some("2026-10-16T10:05:00.000Z")
    );
    assert_eq!(
        state.last_success_at.as_deref(),
        Some("2026-10-16T10:05:00.000Z")
    );
    assert_eq!(
        state.next_due_at.as_deref(),
        Some("2026-10-16T10:05:45.000Z")
    );

    // Idle success persists the 600s idle interval.
    let idle_at = utc("2026-10-17T10:00:00Z");
    scheduler.on_success(idle_at, false).expect("idle success");
    let state = scheduler.record_into_store(&conn).expect("record idle");
    assert_eq!(
        state.next_due_at.as_deref(),
        Some("2026-10-17T10:10:00.000Z")
    );

    // Disabling auto_sync clears a previously persisted next_due.
    let mut disabled_value = minimal_config_value();
    disabled_value["poll"] = json!({"auto_sync": false});
    let disabled_config = validate_config(&disabled_value).expect("valid config");
    let mut disabled = SyncScheduler::new(&disabled_config, NoJitter).expect("scheduler");
    disabled
        .on_success(utc("2026-10-17T11:00:00Z"), false)
        .expect("disabled success");
    let state = disabled.record_into_store(&conn).expect("record disabled");
    assert_eq!(state.next_due_at, None);
    assert_eq!(
        load_sync_state(&conn, source_kind, &endpoint)
            .expect("load")
            .expect("row")
            .next_due_at,
        None
    );
}

#[test]
fn scheduler_resolves_meeting_window_through_injected_clock() {
    let value = config_value("Europe/Prague", &["2026-10-16"], "09:00", "18:00");
    let config = validate_config(&value).expect("valid config");

    // The default fixed-offset clock cannot resolve Europe/Prague.
    let default_scheduler = SyncScheduler::new(&config, NoJitter).expect("scheduler");
    assert_eq!(
        default_scheduler.meeting_active(utc("2026-10-16T07:00:00Z")),
        Err(SchedulerError::UnresolvedTimezone {
            timezone: "Europe/Prague".to_owned()
        })
    );

    // Caller injects the resolved CEST offset for the snapshot.
    let clock = OffsetClock::from_seconds(2 * 3600).expect("offset clock");
    let mut scheduler = SyncScheduler::with_clock(&config, NoJitter, clock).expect("scheduler");
    assert_eq!(
        scheduler.meeting_active(utc("2026-10-16T06:59:59Z")),
        Ok(false)
    );
    assert_eq!(
        scheduler.meeting_active(utc("2026-10-16T07:00:00Z")),
        Ok(true)
    );
    assert_eq!(
        scheduler.meeting_active(utc("2026-10-16T16:00:00Z")),
        Ok(true)
    );
    assert_eq!(
        scheduler.meeting_active(utc("2026-10-16T16:00:01Z")),
        Ok(false)
    );

    let t = utc("2026-10-16T07:00:00Z");
    let active = scheduler.meeting_active(t).expect("active");
    let due = scheduler.on_success(t, active).expect("success");
    assert_eq!(due, Some(utc("2026-10-16T07:00:45Z")));

    let idle_t = utc("2026-10-16T17:00:00Z");
    let active = scheduler.meeting_active(idle_t).expect("idle");
    let due = scheduler.on_success(idle_t, active).expect("idle success");
    assert_eq!(due, Some(utc("2026-10-16T17:10:00Z")));
}

#[test]
fn scheduler_constructor_validates_config() {
    let mut invalid_poll = config();
    invalid_poll.poll.jitter = 1.5;
    assert!(matches!(
        SyncScheduler::new(&invalid_poll, NoJitter),
        Err(SchedulerError::InvalidPoll {
            field: "jitter",
            ..
        })
    ));

    let mut invalid_hours = config();
    invalid_hours.meeting.hours = Hours {
        start: "18:00".to_owned(),
        end: "09:00".to_owned(),
    };
    assert!(matches!(
        SyncScheduler::new(&invalid_hours, NoJitter),
        Err(SchedulerError::InvalidHours { .. })
    ));

    let mut invalid_days = config();
    invalid_days.meeting.days = vec!["2026-13-01".to_owned()];
    assert!(matches!(
        SyncScheduler::new(&invalid_days, NoJitter),
        Err(SchedulerError::InvalidDay { index: 0, .. })
    ));

    assert!(matches!(
        OffsetClock::from_seconds(15 * 3600),
        Err(SchedulerError::InvalidTimezone { .. })
    ));
    let clock = OffsetClock::from_seconds(-5 * 3600).expect("offset clock");
    assert_eq!(offset_seconds(clock.offset()), -5 * 3600);
}

#[test]
fn legacy_minimal_config_matches_legacy_scheduler_test_expectations() {
    // Mirrors tests/test_scheduler.py::test_interval_is_adaptive_and_backs_off
    // with a deterministic NoJitter source.
    let mut value = minimal_config_value();
    value["meeting"]["timezone"] = json!("UTC");
    value["meeting"]["days"] = json!(["2026-10-12", "2026-10-16"]);
    let config = validate_config(&value).expect("valid config");
    let now = utc("2026-10-16T10:00:00Z");
    let idle = utc("2026-10-17T10:00:00Z");

    let mut jitter = NoJitter;
    let active = meeting_is_active(&config.meeting, now).expect("active check");
    assert!(active);
    assert_eq!(current_interval_s(&config.poll, active), 45);
    assert_eq!(
        next_interval_s(&config.poll, active, 0, &mut jitter).expect("interval"),
        45.0
    );
    assert_eq!(
        next_interval_s(&config.poll, active, 2, &mut jitter).expect("interval"),
        180.0
    );
    assert_eq!(
        next_interval_s(&config.poll, active, 10, &mut jitter).expect("interval"),
        900.0
    );

    let active = meeting_is_active(&config.meeting, idle).expect("idle check");
    assert!(!active);
    assert_eq!(current_interval_s(&config.poll, active), 600);
    assert_eq!(
        next_interval_s(&config.poll, active, 0, &mut jitter).expect("interval"),
        600.0
    );
}
