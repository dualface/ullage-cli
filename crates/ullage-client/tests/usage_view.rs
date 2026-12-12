//! The usage view as an outside crate sees it: only public paths, and only
//! the crates `ullage-win` depends on (`ullage-client`, `ullage-protocol`,
//! `chrono`).

use chrono::{TimeZone, Utc};
use ullage_cli::usage_view::{
    DayDot, FetchError, Reading, ResetView, Severity, UsageNotice, fetch_usage, reset_view,
    usage_cards,
};
use ullage_cli::{ClientError, ControlClient};
use ullage_protocol::{
    CONTROL_PROTOCOL_VERSION, ControlRequest, ControlResponse, ControlResult, MeasurementUnit,
    ProviderId, QueryOutcome, SnapshotPayload, SubscriptionUsage, UsageMeasurement, UsageWindow,
    UsageWindowKind,
};

struct Daemon {
    version: u16,
    result: ControlResult,
}

impl ControlClient for Daemon {
    fn send(&self, request: &ControlRequest) -> Result<ControlResponse, ClientError> {
        Ok(ControlResponse {
            version: self.version,
            request_id: request.request_id.clone(),
            result: self.result.clone(),
            diagnostic: None,
            daemon_version: Some("0.3.5".into()),
        })
    }
}

fn snapshot() -> SnapshotPayload {
    let now = Utc.with_ymd_and_hms(2026, 9, 20, 12, 0, 0).unwrap();
    SnapshotPayload {
        account_id: "personal".into(),
        label: None,
        usage: QueryOutcome::Complete {
            data: SubscriptionUsage {
                provider: ProviderId::new("claude"),
                account_label: None,
                plan: Some("max_20x".into()),
                subscription_expires_at: None,
                observed_at: now,
                windows: vec![UsageWindow {
                    window: UsageWindowKind::FiveHours,
                    resets_at: Some(now + chrono::Duration::seconds(3 * 3_600 + 300)),
                    measurements: vec![UsageMeasurement {
                        name: "included_usage".into(),
                        used: 17.0,
                        limit: Some(100.0),
                        unit: MeasurementUnit::Percent,
                    }],
                }],
            },
        },
        last_success_at: now,
        stale: false,
        last_error: None,
        last_error_at: None,
        metrics: Vec::new(),
    }
}

#[test]
fn an_outside_crate_can_fetch_snapshots_build_cards_and_read_reset_times() {
    let fetch = fetch_usage(&Daemon {
        version: CONTROL_PROTOCOL_VERSION,
        result: ControlResult::Snapshots(vec![snapshot()]),
    })
    .unwrap();
    assert_eq!(fetch.daemon_version.as_deref(), Some("0.3.5"));

    let now = Utc.with_ymd_and_hms(2026, 9, 20, 12, 0, 0).unwrap();
    let cards = usage_cards(&fetch.snapshots, now);
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].title.provider, "claude");
    assert_eq!(cards[0].title.plan.as_deref(), Some("max_20x"));
    assert_eq!(cards[0].notices, Vec::<UsageNotice>::new());
    let row = &cards[0].rows[0];
    assert_eq!(row.name, "5h");
    assert_eq!(row.reading, Reading::Remaining("83%".into()));
    assert_eq!(row.severity, Some(Severity::Ample));

    assert_eq!(
        reset_view(row.resets_in.unwrap()),
        ResetView::Countdown("3h05m".into())
    );
    assert_eq!(reset_view(30 * 86_400), ResetView::Far(30));
    assert!(matches!(reset_view(86_400), ResetView::Days(dots) if dots[6] == DayDot::Left));
}

#[test]
fn an_outside_crate_can_read_the_version_an_older_daemon_supports() {
    // An older daemon answers with its own version on the envelope.
    let mismatch = fetch_usage(&Daemon {
        version: CONTROL_PROTOCOL_VERSION - 1,
        result: ControlResult::ProtocolMismatch {
            supported_version: CONTROL_PROTOCOL_VERSION - 1,
        },
    })
    .unwrap_err();

    assert!(matches!(
        mismatch,
        FetchError::ProtocolMismatch { supported_version, .. }
            if supported_version == CONTROL_PROTOCOL_VERSION - 1
    ));
}
