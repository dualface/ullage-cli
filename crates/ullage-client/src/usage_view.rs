//! What a subscription usage view shows, as data.
//!
//! `ullage tui` and the Windows floating window (`ullage-win`) show the same
//! accounts, rows, row names, readings, and reset times. This module is the
//! one place that decides them: it fetches the snapshots from the daemon,
//! turns them into cards in the order the TUI lists them, and gives each
//! reset time in a structured form. How a card is drawn is up to the caller;
//! nothing here depends on a terminal or a GUI toolkit.
//!
//! The readings are kinds, not sentences. A caller picks its own words for
//! them (the TUI says `remains 83%`, the floating window says `83%`), and the
//! numbers inside are already formatted the way `show` formats them.

use chrono::{DateTime, Utc};
use thiserror::Error;
use ullage_core::QueryOutcome;
use ullage_core::summary::{SummaryValue, UsageSummary};
use ullage_protocol::{
    CONTROL_PROTOCOL_VERSION, ControlRequest, ControlResult, SnapshotPayload, SubscriptionUsage,
};

use crate::errors::sanitize_partial_failure_controls;
use crate::render::{MetricFilterChoice, sanitize_cell};
use crate::table::{
    SECONDS_PER_DAY, SummaryCells, collect_summary_cells, countdown_text, format_money,
    format_number, format_percent,
};
use crate::validate::{
    response_matches_command, result_contains_unsafe_control, to_control_command,
};
use crate::{ClientError, Command, ControlClient, TuiArgs, next_request_id};

/// Remaining quota at or below which a row turns critical, then low.
const CRITICAL_REMAINING: f64 = 0.10;
const LOW_REMAINING: f64 = 0.25;
/// Days a reset can be away and still be drawn as day dots.
const DAY_DOTS: usize = 7;
const SECONDS_PER_HOUR: i64 = 60 * 60;

/// Every account's snapshot, as the daemon answered one `Show` request.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageFetch {
    pub snapshots: Vec<SnapshotPayload>,
    /// Build version of the daemon, `None` for a daemon that predates the
    /// field.
    pub daemon_version: Option<String>,
}

/// Why [`fetch_usage`] has no snapshots.
#[derive(Clone, Debug, Error, PartialEq)]
pub enum FetchError {
    /// Nothing answers on the control endpoint.
    #[error("daemon unavailable")]
    DaemonUnavailable,
    /// The configured control endpoint is malformed.
    #[error("control endpoint is invalid")]
    InvalidEndpoint,
    /// The reply failed transport or validation: wrong protocol version,
    /// wrong request id, a diagnostic, a result that does not answer `Show`,
    /// a control character in the payload, or any other transport failure.
    #[error("daemon response was invalid")]
    InvalidResponse,
    /// The daemon refused the request because it speaks another protocol
    /// version. `result` is the reply as received. A daemon puts its own
    /// protocol version on such a reply, so `reply_version` is usually not
    /// the version this client speaks; `ullage tui` words the reply as a
    /// mismatch only when the two are equal, and as an invalid reply
    /// otherwise.
    #[error("daemon supports control protocol version {supported_version}")]
    ProtocolMismatch {
        supported_version: u16,
        reply_version: u16,
        result: Box<ControlResult>,
    },
    /// The daemon answered with [`ControlResult::Error`]. The rules for a
    /// request for every account accept no error reply, so this is the one
    /// failure that is not a valid answer to `Show`: it has passed the
    /// protocol version, request id, diagnostic, and control character
    /// checks, and nothing else. `ullage tui` words it as an invalid reply.
    #[error("daemon answered with an error")]
    Daemon(Box<ControlResult>),
}

/// Asks the daemon for every account's snapshot once and validates the
/// reply: request id, no diagnostic, protocol version, a result that answers
/// `Show`, and no unsafe control characters. Two replies are classified on
/// their own terms. A protocol mismatch is accepted on the envelope version
/// of a daemon that supports another version, if the envelope names the
/// version the reply says the daemon supports; the rules for `Show` accept
/// it on the client's own version only. A daemon error is accepted without
/// the check of the result type, which rejects every error reply to `Show`.
pub fn fetch_usage(client: &dyn ControlClient) -> Result<UsageFetch, FetchError> {
    let command = Command::Tui(TuiArgs::default());
    let request_id = next_request_id();
    let request = ControlRequest::new(&request_id, to_control_command(&command));
    let mut response = client.send(&request).map_err(|error| match error {
        ClientError::DaemonUnavailable => FetchError::DaemonUnavailable,
        ClientError::InvalidEndpoint => FetchError::InvalidEndpoint,
        _ => FetchError::InvalidResponse,
    })?;
    sanitize_partial_failure_controls(&mut response.result);
    if response.request_id != request_id || response.diagnostic.is_some() {
        return Err(FetchError::InvalidResponse);
    }
    // Checked before the version: a daemon on another protocol version
    // answers with its own version, and that reply is the only way to learn
    // which version it supports.
    if let ControlResult::ProtocolMismatch { supported_version } = response.result {
        // A daemon writes its own version on both, so a reply that names two
        // versions was not written by a daemon.
        if response.version != CONTROL_PROTOCOL_VERSION && response.version != supported_version {
            return Err(FetchError::InvalidResponse);
        }
        return Err(FetchError::ProtocolMismatch {
            supported_version,
            reply_version: response.version,
            result: Box::new(response.result),
        });
    }
    if response.version != CONTROL_PROTOCOL_VERSION {
        return Err(FetchError::InvalidResponse);
    }
    if matches!(response.result, ControlResult::Error(_)) {
        return if result_contains_unsafe_control(&response.result) {
            Err(FetchError::InvalidResponse)
        } else {
            Err(FetchError::Daemon(Box::new(response.result)))
        };
    }
    if !response_matches_command(&command, &response.result) {
        return Err(FetchError::InvalidResponse);
    }
    match response.result {
        ControlResult::Snapshots(snapshots) => Ok(UsageFetch {
            snapshots,
            daemon_version: response.daemon_version,
        }),
        _ => Err(FetchError::InvalidResponse),
    }
}

/// One subscription: who it is, what it reads, and what is wrong with it.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageCard {
    pub title: UsageTitle,
    pub rows: Vec<UsageRow>,
    pub notices: Vec<UsageNotice>,
}

/// The names that identify a subscription, free of control characters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageTitle {
    pub provider: String,
    pub plan: Option<String>,
    pub account: String,
    /// Display label for the account: the configured account label when set,
    /// falling back to the provider-reported account label.
    pub label: Option<String>,
}

/// A problem with the whole card rather than with one row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageNotice {
    /// The snapshot is older than the daemon wants it to be.
    Stale,
    /// A quota behind the card has run out.
    LimitReached,
    /// This many items could not be read.
    Unavailable(usize),
    /// The card has no row to show.
    NoMetrics,
}

/// One row: a window or a metric, and what the account has left of it.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageRow {
    /// The row's name, without the prefix every row of the card repeats.
    pub name: String,
    pub reading: Reading,
    /// The metric is switched off, which the TUI marks `(off)`.
    pub off: bool,
    /// Seconds until the window resets; negative when it already has.
    pub resets_in: Option<i64>,
    /// The part of the quota still left, from 0 to 1.
    pub remaining_ratio: Option<f64>,
    /// How alarming `remaining_ratio` is; `None` when there is no ratio.
    pub severity: Option<Severity>,
}

/// What a row reads. Where the variant carries text, it is the formatted
/// number and nothing else: `83%`, `$12.50`, `120 of 500`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reading {
    /// Quota left, as a percentage: `83%`, `<1%`, or `-` when the daemon
    /// sent no usable number.
    Remaining(String),
    /// No quota left.
    UsedUp,
    /// Quota used, as a percentage.
    Used(String),
    /// A prepaid balance: `$12.50`.
    Balance(String),
    /// Money spent: `$3.20`.
    Spent(String),
    /// Credits, with or without their total: `120 of 500`, `120`.
    Credits(String),
    /// Credits without a cap.
    CreditsUnlimited,
    /// A plain count, with or without its limit: `12 of 50`, `12`.
    Counted(String),
    /// The metric is switched off.
    Disabled,
}

impl Reading {
    pub(crate) fn from_value(value: &SummaryValue) -> Self {
        match value {
            SummaryValue::Remains(percent) => Self::remaining(*percent),
            SummaryValue::Used(percent) => Self::Used(format_percent(*percent)),
            SummaryValue::Balance { amount, currency } => {
                Self::Balance(format_money(*amount, &currency.code))
            }
            SummaryValue::Spent {
                amount, currency, ..
            } => Self::Spent(format_money(*amount, &currency.code)),
            SummaryValue::Credits { used, limit } => Self::Credits(count_text(*used, *limit)),
            SummaryValue::CreditsUnlimited => Self::CreditsUnlimited,
            SummaryValue::Counted { used, limit } => Self::Counted(count_text(*used, *limit)),
            SummaryValue::Disabled => Self::Disabled,
        }
    }

    /// How much is left, in words when the number alone would mislead. `0%`
    /// reads like a measurement that came back empty rather than like quota
    /// that is gone, and since the percentage is rounded it also covers
    /// everything under half a percent, which is still usable.
    fn remaining(percent: f64) -> Self {
        if !percent.is_finite() {
            return Self::Remaining(format_percent(percent));
        }
        if percent <= 0.0 {
            return Self::UsedUp;
        }
        if percent < 0.5 {
            return Self::Remaining("<1%".into());
        }
        Self::Remaining(format_percent(percent))
    }

    /// The word the TUI and `show` put before the number.
    pub(crate) fn verb(&self) -> &'static str {
        match self {
            Self::Remaining(_) => "remains",
            Self::UsedUp => "used up",
            Self::Used(_) | Self::Counted(_) => "used",
            Self::Balance(_) => "balance",
            Self::Spent(_) => "",
            Self::Credits(_) | Self::CreditsUnlimited => "credits",
            Self::Disabled => "disabled",
        }
    }

    /// The number the TUI and `show` put after the verb; empty for a reading
    /// that is only a word.
    pub(crate) fn amount(&self) -> &str {
        match self {
            Self::Remaining(text)
            | Self::Used(text)
            | Self::Balance(text)
            | Self::Spent(text)
            | Self::Credits(text)
            | Self::Counted(text) => text,
            Self::CreditsUnlimited => "unlimited",
            Self::UsedUp | Self::Disabled => "",
        }
    }
}

fn count_text(used: f64, limit: Option<f64>) -> String {
    match limit {
        Some(limit) => format!("{} of {}", format_number(used), format_number(limit)),
        None => format_number(used),
    }
}

/// How alarming a remaining quota is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    /// More than a quarter left.
    Ample,
    /// More than a tenth and at most a quarter left.
    Low,
    /// At most a tenth left.
    Critical,
}

impl Severity {
    /// The severity of `remaining_ratio`, the part of the quota still left.
    pub fn of(remaining_ratio: f64) -> Self {
        if remaining_ratio <= CRITICAL_REMAINING {
            Self::Critical
        } else if remaining_ratio <= LOW_REMAINING {
            Self::Low
        } else {
            Self::Ample
        }
    }
}

/// Every account's card, in the order the TUI lists them: provider first,
/// then account, neither case deciding the order.
pub fn usage_cards(snapshots: &[SnapshotPayload], now: DateTime<Utc>) -> Vec<UsageCard> {
    let mut cards = snapshots
        .iter()
        .map(|snapshot| usage_card(snapshot, now))
        .collect::<Vec<_>>();
    // The daemon hands the snapshots over in its own order, which changes as
    // accounts are added; a view reads better when a subscription sits where
    // it sat last time.
    cards.sort_by_key(|card| sort_key(&card.title));
    cards
}

/// The original spelling breaks a tie, so two accounts differing only in
/// case keep a stable order.
fn sort_key(title: &UsageTitle) -> (String, String, String, String) {
    (
        title.provider.to_lowercase(),
        title.account.to_lowercase(),
        title.provider.clone(),
        title.account.clone(),
    )
}

fn usage_card(snapshot: &SnapshotPayload, now: DateTime<Utc>) -> UsageCard {
    let usage = usage_data(&snapshot.usage);
    let summary = MetricFilterChoice::default()
        .for_saved(&snapshot.metrics)
        .summarize(usage);
    let mut notices = Vec::new();
    if snapshot.stale {
        notices.push(UsageNotice::Stale);
    }
    if summary.limit_reached {
        notices.push(UsageNotice::LimitReached);
    }
    if let QueryOutcome::Partial { failures, .. } = &snapshot.usage {
        notices.push(UsageNotice::Unavailable(failures.len()));
    }
    if summary.rows.is_empty() {
        notices.push(UsageNotice::NoMetrics);
    }
    UsageCard {
        title: usage_title(usage, snapshot.label.as_deref(), &snapshot.account_id),
        rows: usage_rows(&summary, now),
        notices,
    }
}

fn usage_title(
    usage: &SubscriptionUsage,
    configured_label: Option<&str>,
    account_id: &str,
) -> UsageTitle {
    UsageTitle {
        provider: sanitize_cell(usage.provider.as_str()).to_owned(),
        plan: non_blank_cell(usage.plan.as_deref()),
        account: sanitize_cell(account_id).to_owned(),
        label: non_blank_cell(configured_label)
            .or_else(|| non_blank_cell(usage.account_label.as_deref())),
    }
}

fn non_blank_cell(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| sanitize_cell(text).to_owned())
}

fn usage_data(outcome: &QueryOutcome<SubscriptionUsage>) -> &SubscriptionUsage {
    match outcome {
        QueryOutcome::Complete { data } | QueryOutcome::Partial { data, .. } => data,
    }
}

/// Reuses the table's cells, so a view names windows, metrics, and readings
/// exactly as `show` does, and hides the same rows.
pub(crate) fn usage_rows(summary: &UsageSummary, now: DateTime<Utc>) -> Vec<UsageRow> {
    let mut rows = collect_summary_cells(&summary.rows, now)
        .into_iter()
        .map(usage_row)
        .collect::<Vec<_>>();
    strip_shared_prefix(&mut rows);
    rows
}

fn usage_row(cell: SummaryCells) -> UsageRow {
    UsageRow {
        name: cell.identity,
        reading: cell.reading,
        off: cell.disabled,
        resets_in: cell.resets_in,
        remaining_ratio: cell.remaining_ratio,
        severity: cell.remaining_ratio.map(Severity::of),
    }
}

/// The characters that join a window to a metric in a row's name.
const NAME_SEPARATORS: [char; 3] = ['-', '_', ' '];

/// Drops a leading name every row of the card repeats, with the separator
/// behind it: Cursor calls all of its windows `monthly-...`, and the word
/// says nothing once it is on every row. A card keeps the name when a row
/// would be left with nothing of its own, and a single-row card keeps it
/// too, because there is no repetition to remove.
fn strip_shared_prefix(rows: &mut [UsageRow]) {
    while let Some(prefix) = shared_prefix(rows) {
        for row in rows.iter_mut() {
            row.name = row.name[prefix..]
                .trim_start_matches(NAME_SEPARATORS)
                .to_owned();
        }
    }
}

/// The length of the leading segment every row shares, when dropping it
/// leaves each row a name.
fn shared_prefix(rows: &[UsageRow]) -> Option<usize> {
    if rows.len() < 2 {
        return None;
    }
    let first = rows.first()?.name.as_str();
    let prefix = first.find(NAME_SEPARATORS)?;
    if prefix == 0 {
        return None;
    }
    rows.iter()
        .all(|row| {
            row.name.get(..prefix) == Some(&first[..prefix])
                && !row.name[prefix..]
                    .trim_start_matches(NAME_SEPARATORS)
                    .is_empty()
                && row.name[prefix..].starts_with(NAME_SEPARATORS)
        })
        .then_some(prefix)
}

/// How long until a window resets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResetView {
    /// Under a day, the exact wait spelled out: `3h05m`, `12m`, `<1m`.
    Countdown(String),
    /// From a day to a week: seven dots, the days already counted off first,
    /// then the part of a day, then each day still to wait. A part of a day
    /// longer than sixteen hours is a [`DayDot::Left`], so a dot is not
    /// always a full 24 hours.
    Days([DayDot; DAY_DOTS]),
    /// More than a week: the rounded-up number of days.
    Far(i64),
}

/// One of the seven dots of [`ResetView::Days`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DayDot {
    /// A day already counted off.
    Spent,
    /// A day still to wait: a whole day, or a part of a day longer than
    /// sixteen hours, which counts as a whole one.
    Left,
    /// Less than two hours of the last day remain.
    UnderTwoHours,
    /// Two hours or more, and less than six, remain.
    UnderSixHours,
    /// Six hours or more, and at most sixteen, remain.
    UpToSixteenHours,
}

/// The wait of `seconds` until a reset. A reset that has already passed
/// reads as `<1m`: the snapshot is older than the reset, so the next window
/// has begun and no wait is left.
pub fn reset_view(seconds: i64) -> ResetView {
    let seconds = seconds.max(0);
    if seconds < SECONDS_PER_DAY {
        return ResetView::Countdown(countdown_text(seconds));
    }
    // Spelled out rather than `seconds + SECONDS_PER_DAY - 1` so a reset
    // near `i64::MAX` cannot overflow.
    let whole_days = seconds / SECONDS_PER_DAY;
    let remainder = seconds % SECONDS_PER_DAY;
    let days = whole_days + i64::from(remainder != 0);
    if days > DAY_DOTS as i64 {
        return ResetView::Far(days);
    }
    let mut dots = Vec::with_capacity(DAY_DOTS);
    dots.resize(DAY_DOTS - days as usize, DayDot::Spent);
    if remainder != 0 {
        dots.push(if remainder < 2 * SECONDS_PER_HOUR {
            DayDot::UnderTwoHours
        } else if remainder < 6 * SECONDS_PER_HOUR {
            DayDot::UnderSixHours
        } else if remainder <= 16 * SECONDS_PER_HOUR {
            DayDot::UpToSixteenHours
        } else {
            DayDot::Left
        });
    }
    dots.resize(DAY_DOTS, DayDot::Left);
    ResetView::Days(dots.try_into().expect("seven day dots"))
}

#[cfg(test)]
#[path = "usage_view_tests.rs"]
mod tests;
