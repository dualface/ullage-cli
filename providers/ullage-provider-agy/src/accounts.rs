//! Read the account poller's report without launching a mount helper.

use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use ullage_core::{ProviderError, ProviderResult};

use super::{AgyGroup, AgyUsage};

// The poller waits up to 15 minutes between rounds when idle. Allow one
// additional default Ullage interval for staggered polls and slow responses.
const MAX_AGE: TimeDelta = TimeDelta::minutes(20);

/// Only redirect agy-N links to agy-accounts. An unrelated launcher with
/// the same name must still run its own usage command.
pub(super) fn launcher(binary: &Path) -> Option<(PathBuf, u32)> {
    let suffix = binary.file_name()?.to_str()?.strip_prefix("agy-")?;
    let account = suffix.parse::<u32>().ok()?;
    if account == 0 || account.to_string() != suffix {
        return None;
    }
    let target = binary.canonicalize().ok()?;
    (target.file_name()? == "agy-accounts").then_some((target, account))
}

#[derive(Deserialize)]
struct Report {
    daemon_running: bool,
    accounts: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    account: u32,
    usage: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Record {
    account: u32,
    ok: bool,
    last_success_at: Option<DateTime<Utc>>,
    groups: Vec<AgyGroup>,
}

pub(super) fn parse_report(
    stdout: &[u8],
    account: u32,
    now: DateTime<Utc>,
) -> ProviderResult<AgyUsage> {
    let invalid = |error| ProviderError::ProtocolIncompatible {
        message: format!("unrecognized agy-accounts usage report: {error}"),
    };
    let report: Report = serde_json::from_slice(stdout).map_err(invalid)?;
    if !report.daemon_running {
        return Err(ProviderError::Network {
            message: "agy-accounts is stopped; run `agy-accounts usage` in a terminal".into(),
        });
    }
    let usage = report
        .accounts
        .into_iter()
        .find(|entry| entry.account == account)
        .and_then(|entry| entry.usage)
        .ok_or_else(|| ProviderError::Network {
            message: format!("agy-accounts has no usage yet for agy-{account}"),
        })?;
    let record: Record = serde_json::from_value(usage).map_err(invalid)?;
    if record.account != account {
        return Err(ProviderError::ProtocolIncompatible {
            message: format!("agy-accounts returned a mismatched record for agy-{account}"),
        });
    }
    // A failed poll keeps the previous successful groups in the report.
    let Some(observed_at) = record
        .last_success_at
        .filter(|at| record.ok && *at <= now && now - *at <= MAX_AGE)
    else {
        return Err(ProviderError::Network {
            message: format!("agy-accounts has no recent successful poll for agy-{account}"),
        });
    };
    if record.groups.iter().all(|group| group.buckets.is_empty()) {
        return Err(ProviderError::ProtocolIncompatible {
            message: format!("agy-accounts returned no quota buckets for agy-{account}"),
        });
    }
    Ok(AgyUsage {
        groups: record.groups,
        observed_at: Some(observed_at),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn report(at: DateTime<Utc>) -> Value {
        json!({
            "daemon_running": true,
            "accounts": [
                {"account": 1, "usage": null},
                {"account": 3, "alias": "agy-1", "usage": {
                    "account": 3, "ok": true, "last_success_at": at,
                    "groups": [{"name": "G", "buckets": [
                        {"id": "weekly", "remaining_fraction": 0.35}
                    ]}]
                }}
            ]
        })
    }

    #[test]
    fn rejects_unavailable_stale_or_mismatched_records() {
        let now = Utc::now();
        let read = |value: &Value, id| parse_report(&serde_json::to_vec(value).unwrap(), id, now);
        let mut value = report(now);
        assert!(read(&value, 1).is_err());
        assert!(read(&value, 2).is_err());
        assert!(read(&report(now - MAX_AGE), 3).is_ok());
        assert!(read(&report(now - MAX_AGE - TimeDelta::seconds(1)), 3).is_err());
        assert!(read(&report(now + TimeDelta::minutes(1)), 3).is_err());
        value["daemon_running"] = json!(false);
        assert!(read(&value, 3).is_err());
        for (key, bad) in [
            ("ok", json!(false)),
            ("account", json!(2)),
            ("last_success_at", Value::Null),
            ("groups", json!([])),
        ] {
            let mut value = report(now);
            value["accounts"][1]["usage"][key] = bad;
            assert!(read(&value, 3).is_err(), "{key}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_link_reads_its_own_poll_without_starting_a_daemon() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        use ullage_core::{Provider, QueryOutcome, UsageQuery};

        let dir = tempfile::tempdir().unwrap();
        let command = dir.path().join("agy-accounts");
        let at = Utc::now() - TimeDelta::minutes(10);
        let script = format!(
            r#"#!/bin/sh
[ "${{0##*/}}" = agy-accounts ] || exit 1
[ "$*" = 'usage --json' ] || exit 2
[ "$AGY_ACCOUNTS_NO_AUTOSTART" = 1 ] || exit 3
echo '{}'
"#,
            report(at)
        );
        std::fs::write(&command, script).unwrap();
        std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = dir.path().join("agy-3");
        symlink("agy-accounts", &link).unwrap();
        let provider = crate::AgyProvider::with_binary(link);
        let QueryOutcome::Complete { data } = provider.query(UsageQuery::default()).await.unwrap()
        else {
            panic!("expected a complete outcome");
        };
        let usage = provider.normalize(data).unwrap();
        assert_eq!(usage.observed_at, at);
        assert_eq!(usage.windows[0].measurements[0].used, 65.0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn standalone_numbered_launcher_keeps_its_own_command_and_safe_diagnostics() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let command = dir.path().join("agy-2");
        std::fs::write(
            &command,
            "#!/bin/sh\necho 'error\nmore detail' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(launcher(&command).is_none());
        let err = crate::run_usage_with(command).await.unwrap_err();
        assert!(err.to_string().contains("error more detail"));
    }
}
