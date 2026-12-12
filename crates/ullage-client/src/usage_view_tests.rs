use chrono::{TimeZone, Utc};
use ullage_core::summary::{Currency, SummaryRow, SummaryValue, UsageSummary};
use ullage_protocol::{
    ControlCommand, ControlError, ControlResponse, MeasurementUnit, PartialFailure, ProviderId,
    QueryOutcome, SubscriptionUsage, UsageMeasurement, UsageWindow, UsageWindowKind,
};

use super::*;

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 20, 12, 0, 0).unwrap()
}

fn summary(rows: Vec<SummaryRow>) -> UsageSummary {
    UsageSummary {
        rows,
        limit_reached: false,
        observed_at: now(),
        expires_at: None,
    }
}

fn row(window: &str, metric: &str, value: SummaryValue) -> SummaryRow {
    SummaryRow {
        window: window.into(),
        metric: metric.into(),
        value,
        resets_at: None,
        remaining_ratio: None,
        disabled: false,
    }
}

fn usd(amount: f64) -> (f64, Currency) {
    (amount, Currency { code: "USD".into() })
}

/// The readings of one row per value, in the order given.
fn readings(values: Vec<SummaryValue>) -> Vec<Reading> {
    let rows = values
        .into_iter()
        .enumerate()
        // A window of its own per row, so no name is shared and stripped.
        .map(|(index, value)| row(&format!("window{index}"), "usage", value))
        .collect();
    usage_rows(&summary(rows), now())
        .into_iter()
        .map(|row| row.reading)
        .collect()
}

#[test]
fn every_kind_of_summary_value_has_its_own_reading() {
    let (balance, currency) = usd(12.5);
    let (spent, _) = usd(3.2);
    let readings = readings(vec![
        SummaryValue::Remains(83.0),
        SummaryValue::Remains(0.0),
        SummaryValue::Used(34.0),
        SummaryValue::Balance {
            amount: balance,
            currency: currency.clone(),
        },
        SummaryValue::Spent {
            amount: spent,
            limit: 10.0,
            currency,
        },
        SummaryValue::Credits {
            used: 120.0,
            limit: Some(500.0),
        },
        SummaryValue::CreditsUnlimited,
        SummaryValue::Counted {
            used: 12.0,
            limit: Some(50.0),
        },
        SummaryValue::Disabled,
    ]);

    assert_eq!(
        readings,
        [
            Reading::Remaining("83%".into()),
            Reading::UsedUp,
            Reading::Used("34%".into()),
            Reading::Balance("$12.50".into()),
            Reading::Spent("$3.20".into()),
            Reading::Credits("120 of 500".into()),
            Reading::CreditsUnlimited,
            Reading::Counted("12 of 50".into()),
            Reading::Disabled,
        ]
    );
}

#[test]
fn credits_with_no_total_and_counts_with_no_limit_read_as_bare_numbers() {
    let readings = readings(vec![
        SummaryValue::Credits {
            used: 120.0,
            limit: None,
        },
        SummaryValue::Counted {
            used: 12.0,
            limit: None,
        },
    ]);

    assert_eq!(
        readings,
        [
            Reading::Credits("120".into()),
            Reading::Counted("12".into())
        ]
    );
}

#[test]
fn remaining_quota_keeps_a_number_where_the_percentage_would_mislead() {
    // Rounds to 1%, so the number still carries it.
    assert_eq!(
        Reading::from_value(&SummaryValue::Remains(0.6)),
        Reading::Remaining("1%".into())
    );
    // Would round to 0% while quota is left: say how small it is instead.
    assert_eq!(
        Reading::from_value(&SummaryValue::Remains(0.4)),
        Reading::Remaining("<1%".into())
    );
    assert_eq!(
        Reading::from_value(&SummaryValue::Remains(-5.0)),
        Reading::UsedUp
    );
    // No usable number reads as a dash, and keeps its kind.
    assert_eq!(
        Reading::from_value(&SummaryValue::Remains(f64::NAN)),
        Reading::Remaining("-".into())
    );
}

#[test]
fn money_and_counts_without_a_finite_number_read_as_a_dash() {
    let (_, currency) = usd(0.0);
    let readings = readings(vec![
        SummaryValue::Balance {
            amount: f64::INFINITY,
            currency,
        },
        SummaryValue::Credits {
            used: f64::NAN,
            limit: None,
        },
    ]);

    assert_eq!(
        readings,
        [Reading::Balance("-".into()), Reading::Credits("-".into())]
    );
}

#[test]
fn the_tui_words_follow_from_the_reading() {
    let cases = [
        (Reading::Remaining("83%".into()), "remains", "83%"),
        (Reading::UsedUp, "used up", ""),
        (Reading::Used("34%".into()), "used", "34%"),
        (Reading::Balance("$12.50".into()), "balance", "$12.50"),
        (Reading::Spent("$3.20".into()), "", "$3.20"),
        (Reading::Credits("120".into()), "credits", "120"),
        (Reading::CreditsUnlimited, "credits", "unlimited"),
        (Reading::Counted("12".into()), "used", "12"),
        (Reading::Disabled, "disabled", ""),
    ];
    for (reading, verb, amount) in cases {
        assert_eq!((reading.verb(), reading.amount()), (verb, amount));
    }
}

#[test]
fn severity_changes_at_a_quarter_and_at_a_tenth_of_the_quota() {
    let cases = [
        (1.0, Severity::Ample),
        (0.26, Severity::Ample),
        (0.25, Severity::Low),
        (0.11, Severity::Low),
        (0.10, Severity::Critical),
        (0.0, Severity::Critical),
    ];
    for (ratio, severity) in cases {
        assert_eq!(Severity::of(ratio), severity, "{ratio}");
    }
}

#[test]
fn a_row_carries_its_marker_reset_ratio_and_severity() {
    let mut off = row("weekly", "usage", SummaryValue::Remains(40.0));
    off.disabled = true;
    off.resets_at = Some(now() + chrono::Duration::seconds(3 * 3_600 + 300));
    off.remaining_ratio = Some(0.1);
    let plain = row("5h", "usage", SummaryValue::Used(5.0));

    let rows = usage_rows(&summary(vec![off, plain]), now());

    assert_eq!(rows[0].name, "weekly");
    assert!(rows[0].off);
    assert_eq!(rows[0].resets_in, Some(3 * 3_600 + 300));
    assert_eq!(rows[0].remaining_ratio, Some(0.1));
    assert_eq!(rows[0].severity, Some(Severity::Critical));
    assert!(!rows[1].off);
    assert_eq!(rows[1].resets_in, None);
    assert_eq!(rows[1].remaining_ratio, None);
    assert_eq!(rows[1].severity, None);
}

#[test]
fn rows_hide_what_the_table_hides() {
    let rows = usage_rows(
        &summary(vec![
            row("5h", "usage", SummaryValue::Remains(91.0)),
            // A switched-off on-demand row has nothing to show.
            row("weekly", "on demand", SummaryValue::Disabled),
            // A credit balance of zero is noise next to the pool.
            row(
                "credits",
                "",
                SummaryValue::Credits {
                    used: 0.0,
                    limit: None,
                },
            ),
        ]),
        now(),
    );

    let names = rows.iter().map(|row| row.name.as_str()).collect::<Vec<_>>();
    assert_eq!(names, ["5h"]);
}

/// A window whose metric the summary keeps, so the name reads
/// `<window>-<metric>` the way Cursor's monthly windows do.
fn named_row(window: &str, metric: &str, percent: f64) -> SummaryRow {
    row(window, metric, SummaryValue::Remains(percent))
}

fn names(rows: &[UsageRow]) -> Vec<&str> {
    rows.iter().map(|row| row.name.as_str()).collect()
}

fn named(name: &str) -> UsageRow {
    UsageRow {
        name: name.into(),
        reading: Reading::UsedUp,
        off: false,
        resets_in: None,
        remaining_ratio: None,
        severity: None,
    }
}

#[test]
fn a_prefix_every_row_repeats_is_dropped_with_its_separator() {
    // "api" survives compaction as `<window>-api`; "Codex" would collapse
    // to the bare window name and leave nothing to strip the prefix from.
    let rows = usage_rows(
        &summary(vec![
            named_row("monthly", "auto", 91.0),
            named_row("monthly", "api", 40.0),
        ]),
        now(),
    );

    assert_eq!(names(&rows), ["auto", "api"]);
}

#[test]
fn the_shared_prefix_stays_when_a_row_would_lose_its_whole_name() {
    // `monthly` alone has nothing behind the prefix, so dropping it would
    // leave that row nameless.
    let mut rows = vec![named("monthly-auto"), named("monthly")];

    strip_shared_prefix(&mut rows);

    assert_eq!(names(&rows), ["monthly-auto", "monthly"]);
}

#[test]
fn a_prefix_shared_through_several_segments_is_dropped_whole() {
    let mut rows = vec![
        named("monthly-on demand-auto"),
        named("monthly-on demand-api"),
    ];

    strip_shared_prefix(&mut rows);

    assert_eq!(names(&rows), ["auto", "api"]);
}

#[test]
fn a_single_row_card_keeps_its_full_name() {
    let rows = usage_rows(&summary(vec![named_row("monthly", "auto", 91.0)]), now());

    assert_eq!(names(&rows), ["monthly-auto"]);
}

#[test]
fn rows_with_nothing_in_common_are_left_alone() {
    let rows = usage_rows(
        &summary(vec![
            row("5h", "usage", SummaryValue::Remains(91.0)),
            row("weekly", "usage", SummaryValue::Remains(40.0)),
        ]),
        now(),
    );

    assert_eq!(names(&rows), ["5h", "weekly"]);
}

fn snapshot(provider: &str, account_id: &str) -> SnapshotPayload {
    SnapshotPayload {
        account_id: account_id.into(),
        label: None,
        usage: QueryOutcome::Complete {
            data: SubscriptionUsage {
                provider: ProviderId::new(provider),
                account_label: None,
                plan: None,
                subscription_expires_at: None,
                observed_at: now(),
                windows: Vec::new(),
            },
        },
        last_success_at: now(),
        stale: false,
        last_error: None,
        last_error_at: None,
        metrics: Vec::new(),
    }
}

#[test]
fn cards_are_ordered_by_provider_then_account() {
    let cards = usage_cards(
        &[
            snapshot("cursor", "work"),
            snapshot("claude", "personal"),
            snapshot("Claude", "Backup"),
            snapshot("claude", "alpha"),
        ],
        now(),
    );

    // Case decides nothing: `Backup` sorts before `alpha`, and `Claude`
    // stays with `claude`.
    let order = cards
        .iter()
        .map(|card| (card.title.provider.as_str(), card.title.account.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        order,
        [
            ("claude", "alpha"),
            ("Claude", "Backup"),
            ("claude", "personal"),
            ("cursor", "work")
        ]
    );
}

#[test]
fn a_title_names_the_provider_the_plan_and_the_account_without_control_characters() {
    let mut planned = snapshot("claude", "personal");
    if let QueryOutcome::Complete { data } = &mut planned.usage {
        data.plan = Some("max_20x".into());
    }
    let mut blank_plan = snapshot("codex", "work");
    if let QueryOutcome::Complete { data } = &mut blank_plan.usage {
        data.plan = Some("  ".into());
    }
    let unsafe_account = snapshot("cursor", "evil\x1b[31m");

    let cards = usage_cards(&[planned, blank_plan, unsafe_account], now());

    let titles = cards.into_iter().map(|card| card.title).collect::<Vec<_>>();
    assert_eq!(
        titles,
        [
            UsageTitle {
                provider: "claude".into(),
                plan: Some("max_20x".into()),
                account: "personal".into(),
                label: None,
            },
            UsageTitle {
                provider: "codex".into(),
                plan: None,
                account: "work".into(),
                label: None,
            },
            UsageTitle {
                provider: "cursor".into(),
                plan: None,
                account: "[redacted]".into(),
                label: None,
            },
        ]
    );
}

#[test]
fn a_title_prefers_the_configured_label_over_the_provider_label() {
    let mut configured = snapshot("claude", "acct-1");
    configured.label = Some("work".into());
    if let QueryOutcome::Complete { data } = &mut configured.usage {
        data.account_label = Some("person@example.test".into());
    }

    let mut fallback = snapshot("codex", "acct-2");
    fallback.label = Some("   ".into());
    if let QueryOutcome::Complete { data } = &mut fallback.usage {
        data.account_label = Some("team@example.test".into());
    }

    let mut unlabeled = snapshot("cursor", "acct-3");
    if let QueryOutcome::Complete { data } = &mut unlabeled.usage {
        data.account_label = Some("  ".into());
    }

    let mut unsafe_label = snapshot("devin", "acct-4");
    unsafe_label.label = Some("bad\x1b[31m".into());

    let cards = usage_cards(&[configured, fallback, unlabeled, unsafe_label], now());
    let labels: Vec<(&str, Option<&str>)> = cards
        .iter()
        .map(|card| (card.title.provider.as_str(), card.title.label.as_deref()))
        .collect();
    assert_eq!(
        labels,
        [
            ("claude", Some("work")),
            ("codex", Some("team@example.test")),
            ("cursor", None),
            ("devin", Some("[redacted]")),
        ]
    );
}

#[test]
fn a_card_with_every_problem_carries_all_four_notices() {
    let mut stale = snapshot("claude", "personal");
    stale.stale = true;
    stale.usage = QueryOutcome::Partial {
        data: usage_data(&stale.usage).clone(),
        failures: vec![
            PartialFailure {
                scope: "weekly".into(),
                message: "timeout".into(),
            },
            PartialFailure {
                scope: "5h".into(),
                message: "timeout".into(),
            },
        ],
    };

    let cards = usage_cards(&[stale], now());

    // The snapshot has no windows, so there is nothing to summarize.
    assert_eq!(
        cards[0].notices,
        [
            UsageNotice::Stale,
            UsageNotice::Unavailable(2),
            UsageNotice::NoMetrics
        ]
    );
}

#[test]
fn a_card_whose_quota_ran_out_says_so() {
    let mut snapshot = snapshot("claude", "personal");
    let mut data = usage_data(&snapshot.usage).clone();
    data.windows = vec![UsageWindow {
        window: UsageWindowKind::FiveHours,
        resets_at: None,
        measurements: vec![
            UsageMeasurement {
                name: "codex_usage".into(),
                used: 80.0,
                limit: Some(100.0),
                unit: MeasurementUnit::Percent,
            },
            UsageMeasurement {
                name: "limit_reached".into(),
                used: 1.0,
                limit: Some(1.0),
                unit: MeasurementUnit::Other {
                    id: "boolean".into(),
                    label: "Boolean".into(),
                },
            },
        ],
    }];
    snapshot.usage = QueryOutcome::Complete { data };

    let cards = usage_cards(&[snapshot], now());

    assert_eq!(cards[0].notices, [UsageNotice::LimitReached]);
    assert_eq!(cards[0].rows.len(), 1);
}

#[test]
fn a_reset_under_a_day_away_is_a_countdown() {
    let cases = [
        (86_400 - 1, "23h59m"),
        (3 * 3_600 + 300, "3h05m"),
        (12 * 60, "12m"),
        (30, "<1m"),
        (0, "<1m"),
        // A reset that has passed reads as no wait at all.
        (-3_600, "<1m"),
    ];
    for (seconds, text) in cases {
        assert_eq!(
            reset_view(seconds),
            ResetView::Countdown(text.into()),
            "{seconds}s"
        );
    }
}

fn days(spent: usize, partial: Option<DayDot>, left: usize) -> ResetView {
    let mut dots = vec![DayDot::Spent; spent];
    dots.extend(partial);
    dots.extend(vec![DayDot::Left; left]);
    ResetView::Days(dots.try_into().unwrap())
}

#[test]
fn a_reset_up_to_a_week_away_is_seven_day_dots() {
    use DayDot::{UnderSixHours, UnderTwoHours, UpToSixteenHours};
    let hour = 3_600;
    let day = 86_400;
    let cases = [
        (7 * day, days(0, None, 7)),
        // Nearly a whole day on top of six is a whole day: seven in all.
        (7 * day - 1, days(0, Some(DayDot::Left), 6)),
        (6 * day + hour, days(0, Some(UnderTwoHours), 6)),
        (2 * day, days(5, None, 2)),
        (day, days(6, None, 1)),
        (day + 1, days(5, Some(UnderTwoHours), 1)),
        (day + 2 * hour - 1, days(5, Some(UnderTwoHours), 1)),
        (day + 2 * hour, days(5, Some(UnderSixHours), 1)),
        (day + 6 * hour - 1, days(5, Some(UnderSixHours), 1)),
        (day + 6 * hour, days(5, Some(UpToSixteenHours), 1)),
        (day + 16 * hour, days(5, Some(UpToSixteenHours), 1)),
        // More than sixteen hours of the last day count as a whole day.
        (day + 16 * hour + 1, days(5, Some(DayDot::Left), 1)),
    ];
    for (seconds, expected) in cases {
        assert_eq!(reset_view(seconds), expected, "{seconds}s");
    }
}

#[test]
fn a_reset_more_than_a_week_away_is_a_rounded_up_day_count() {
    let day = 86_400;
    assert_eq!(reset_view(7 * day + 1), ResetView::Far(8));
    assert_eq!(reset_view(8 * day), ResetView::Far(8));
    assert_eq!(reset_view(23 * day), ResetView::Far(23));
    assert_eq!(reset_view(i64::MAX), ResetView::Far(i64::MAX / day + 1));
}

/// Answers every request the way the daemon would, or refuses.
struct Daemon {
    answer: fn(&ControlRequest) -> Result<ControlResponse, ClientError>,
}

impl ControlClient for Daemon {
    fn send(&self, request: &ControlRequest) -> Result<ControlResponse, ClientError> {
        (self.answer)(request)
    }
}

fn respond(
    request: &ControlRequest,
    result: ControlResult,
) -> Result<ControlResponse, ClientError> {
    Ok(ControlResponse {
        version: CONTROL_PROTOCOL_VERSION,
        request_id: request.request_id.clone(),
        result,
        diagnostic: None,
        daemon_version: None,
    })
}

fn fetch_with(
    answer: fn(&ControlRequest) -> Result<ControlResponse, ClientError>,
) -> Result<UsageFetch, FetchError> {
    fetch_usage(&Daemon { answer })
}

#[test]
fn a_valid_reply_gives_the_snapshots_and_the_daemon_version() {
    let fetch = fetch_with(|request| {
        // One request for every account, and nothing else.
        assert_eq!(request.command, ControlCommand::Show { account_id: None });
        let mut response = respond(
            request,
            ControlResult::Snapshots(vec![snapshot("claude", "personal")]),
        )?;
        response.daemon_version = Some("0.3.5".into());
        Ok(response)
    })
    .unwrap();

    assert_eq!(fetch.snapshots, [snapshot("claude", "personal")]);
    assert_eq!(fetch.daemon_version.as_deref(), Some("0.3.5"));
}

#[test]
fn a_reply_that_does_not_name_a_daemon_version_has_none() {
    let fetch =
        fetch_with(|request| respond(request, ControlResult::Snapshots(Vec::new()))).unwrap();

    assert_eq!(fetch.daemon_version, None);
}

#[test]
fn a_daemon_that_cannot_be_reached_is_unavailable() {
    let error = fetch_with(|_| Err(ClientError::DaemonUnavailable)).unwrap_err();

    assert_eq!(error, FetchError::DaemonUnavailable);
}

#[test]
fn a_malformed_endpoint_is_reported_apart_from_a_missing_daemon() {
    let error = fetch_with(|_| Err(ClientError::InvalidEndpoint)).unwrap_err();

    assert_eq!(error, FetchError::InvalidEndpoint);
}

#[test]
fn any_other_transport_failure_is_an_invalid_response() {
    let error = fetch_with(|_| Err(ClientError::InvalidResponse)).unwrap_err();

    assert_eq!(error, FetchError::InvalidResponse);
}

#[test]
fn a_reply_that_fails_validation_is_an_invalid_response() {
    let wrong_version = fetch_with(|request| {
        let mut response = respond(request, ControlResult::Snapshots(Vec::new()))?;
        response.version = CONTROL_PROTOCOL_VERSION.wrapping_add(1);
        Ok(response)
    });
    let wrong_request = fetch_with(|request| {
        let mut response = respond(request, ControlResult::Snapshots(Vec::new()))?;
        response.request_id = "someone else's".into();
        Ok(response)
    });
    let diagnostic = fetch_with(|request| {
        let mut response = respond(request, ControlResult::Snapshots(Vec::new()))?;
        response.diagnostic = Some("provider said no".into());
        Ok(response)
    });
    let wrong_result = fetch_with(|request| respond(request, ControlResult::Providers(Vec::new())));
    let duplicate = fetch_with(|request| {
        respond(
            request,
            ControlResult::Snapshots(vec![
                snapshot("claude", "personal"),
                snapshot("claude", "personal"),
            ]),
        )
    });

    for result in [
        wrong_version,
        wrong_request,
        diagnostic,
        wrong_result,
        duplicate,
    ] {
        assert_eq!(result.unwrap_err(), FetchError::InvalidResponse);
    }
}

#[test]
fn a_reply_with_control_characters_is_an_invalid_response() {
    let unsafe_snapshot = fetch_with(|request| {
        respond(
            request,
            ControlResult::Snapshots(vec![snapshot("claude", "evil\x1b[31m")]),
        )
    });
    let unsafe_error = fetch_with(|request| {
        respond(
            request,
            ControlResult::Error(ControlError::AccountNotFound {
                account_id: "evil\x1b[31m".into(),
            }),
        )
    });

    assert_eq!(unsafe_snapshot.unwrap_err(), FetchError::InvalidResponse);
    assert_eq!(unsafe_error.unwrap_err(), FetchError::InvalidResponse);
}

#[test]
fn control_characters_in_a_partial_failure_are_redacted_not_fatal() {
    let fetch = fetch_with(|request| {
        let mut snapshot = snapshot("claude", "personal");
        snapshot.usage = QueryOutcome::Partial {
            data: usage_data(&snapshot.usage).clone(),
            failures: vec![PartialFailure {
                scope: "weekly".into(),
                message: "\x1b[31mred".into(),
            }],
        };
        respond(request, ControlResult::Snapshots(vec![snapshot]))
    })
    .unwrap();

    let QueryOutcome::Partial { failures, .. } = &fetch.snapshots[0].usage else {
        panic!("{:?}", fetch.snapshots[0].usage);
    };
    assert_eq!(failures[0].message, "[redacted]");
}

#[test]
fn a_daemon_on_another_protocol_version_keeps_the_version_it_supports() {
    // The reply of a daemon that supports another version carries that
    // version on the envelope, as the daemon builds it.
    let error = fetch_with(|request| {
        let mut response = respond(
            request,
            ControlResult::ProtocolMismatch {
                supported_version: CONTROL_PROTOCOL_VERSION - 1,
            },
        )?;
        response.version = CONTROL_PROTOCOL_VERSION - 1;
        Ok(response)
    })
    .unwrap_err();

    assert_eq!(
        error,
        FetchError::ProtocolMismatch {
            supported_version: CONTROL_PROTOCOL_VERSION - 1,
            reply_version: CONTROL_PROTOCOL_VERSION - 1,
            result: Box::new(ControlResult::ProtocolMismatch {
                supported_version: CONTROL_PROTOCOL_VERSION - 1,
            }),
        }
    );
}

#[test]
fn a_protocol_mismatch_on_the_clients_own_version_keeps_that_version_too() {
    let error = fetch_with(|request| {
        respond(
            request,
            ControlResult::ProtocolMismatch {
                supported_version: 7,
            },
        )
    })
    .unwrap_err();

    assert_eq!(
        error,
        FetchError::ProtocolMismatch {
            supported_version: 7,
            reply_version: CONTROL_PROTOCOL_VERSION,
            result: Box::new(ControlResult::ProtocolMismatch {
                supported_version: 7,
            }),
        }
    );
}

#[test]
fn a_protocol_mismatch_that_names_two_versions_is_an_invalid_response() {
    let error = fetch_with(|request| {
        let mut response = respond(
            request,
            ControlResult::ProtocolMismatch {
                supported_version: CONTROL_PROTOCOL_VERSION,
            },
        )?;
        response.version = CONTROL_PROTOCOL_VERSION - 1;
        Ok(response)
    })
    .unwrap_err();

    assert_eq!(error, FetchError::InvalidResponse);
}

#[test]
fn a_protocol_mismatch_for_another_request_is_an_invalid_response() {
    let error = fetch_with(|request| {
        let mut response = respond(
            request,
            ControlResult::ProtocolMismatch {
                supported_version: 7,
            },
        )?;
        response.request_id = "someone else's".into();
        Ok(response)
    })
    .unwrap_err();

    assert_eq!(error, FetchError::InvalidResponse);
}

#[test]
fn a_daemon_error_keeps_the_reply() {
    let error = fetch_with(|request| respond(request, ControlResult::Error(ControlError::Storage)))
        .unwrap_err();

    assert_eq!(
        error,
        FetchError::Daemon(Box::new(ControlResult::Error(ControlError::Storage)))
    );
}
