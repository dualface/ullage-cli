//! Antigravity CLI (`agy`) quota polling.
//!
//! `agy` exposes no API that ullage could call with a credential of its own:
//! the only usage source is `agy usage --json`, which reads the sign-in the
//! local `agy` installation already holds. The provider therefore keeps no
//! credential, signs in by checking that the command works, and reports
//! whichever account `agy` itself is signed in to. Several ullage accounts
//! for this provider would all show that same account.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use ullage_auth::{
    AuthChallenge, AuthCompleteRequest, AuthMethod, AuthStartRequest, AuthState, LogoutRequest,
};
use ullage_core::{
    Capability, MeasurementUnit, Provider, ProviderDescriptor, ProviderError, ProviderId,
    ProviderResult, QueryOutcome, SubscriptionUsage, UsageMeasurement, UsageQuery, UsageWindow,
    UsageWindowKind,
};

pub const PROVIDER_ID: &str = "agy";
/// Overrides the `agy` executable, for daemons whose PATH lacks it.
pub const BINARY_ENV: &str = "ULLAGE_AGY_BIN";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
static FLOW_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Deserialize)]
pub struct AgyUsageOutput {
    #[serde(default)]
    pub status: String,
    pub command: AgyCommand,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgyCommand {
    pub data: AgyUsage,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgyUsage {
    #[serde(default)]
    pub groups: Vec<AgyGroup>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgyGroup {
    pub name: String,
    #[serde(default)]
    pub buckets: Vec<AgyBucket>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AgyBucket {
    pub id: String,
    #[serde(default)]
    pub window: String,
    pub remaining_fraction: f64,
    pub reset_time: Option<DateTime<Utc>>,
}

#[derive(Default)]
pub struct AgyProvider {
    binary: Option<PathBuf>,
}

impl AgyProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// Uses a fixed executable instead of the PATH lookup.
    pub fn with_binary(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: Some(binary.into()),
        }
    }

    fn resolve_binary(&self) -> Option<PathBuf> {
        if let Some(binary) = &self.binary {
            return binary.is_file().then(|| binary.clone());
        }
        if let Some(binary) = std::env::var_os(BINARY_ENV).filter(|value| !value.is_empty()) {
            let binary = PathBuf::from(binary);
            return binary.is_file().then_some(binary);
        }
        let mut candidates: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).collect())
            .unwrap_or_default();
        // A daemon started by a service manager often runs without the
        // user's shell PATH, while the agy installer targets ~/.local/bin.
        if let Some(home) = std::env::var_os("HOME") {
            candidates.push(Path::new(&home).join(".local/bin"));
        }
        candidates
            .into_iter()
            .map(|dir| dir.join(executable_name()))
            .find(|candidate| candidate.is_file())
    }

    async fn run_usage(&self) -> ProviderResult<AgyUsage> {
        let binary = self.resolve_binary().ok_or_else(not_installed)?;
        let mut command = tokio::process::Command::new(binary);
        command
            .args(["usage", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let output = tokio::time::timeout(COMMAND_TIMEOUT, command.output())
            .await
            .map_err(|_| ProviderError::Network {
                message: "agy usage timed out".into(),
            })?
            .map_err(|error| ProviderError::Network {
                message: format!("agy usage could not start: {error}"),
            })?;
        if !output.status.success() {
            return Err(ProviderError::AuthenticationInvalid {
                message: format!(
                    "agy usage exited with {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            });
        }
        parse_usage(&output.stdout)
    }
}

fn executable_name() -> &'static str {
    if cfg!(windows) { "agy.exe" } else { "agy" }
}

fn not_installed() -> ProviderError {
    ProviderError::AuthenticationInvalid {
        message: format!("agy executable not found; install agy or set {BINARY_ENV}"),
    }
}

pub fn parse_usage(stdout: &[u8]) -> ProviderResult<AgyUsage> {
    let output: AgyUsageOutput =
        serde_json::from_slice(stdout).map_err(|error| ProviderError::ProtocolIncompatible {
            message: format!("agy usage output is not recognized: {error}"),
        })?;
    if !output.status.is_empty() && output.status != "SUCCESS" {
        return Err(ProviderError::AuthenticationInvalid {
            message: format!("agy usage reported status {}", output.status),
        });
    }
    Ok(output.command.data)
}

pub fn normalize_usage(usage: AgyUsage, observed_at: DateTime<Utc>) -> SubscriptionUsage {
    let windows = usage
        .groups
        .iter()
        .flat_map(|group| {
            group.buckets.iter().map(move |bucket| {
                let remaining = bucket.remaining_fraction.clamp(0.0, 1.0);
                UsageWindow {
                    window: UsageWindowKind::Other {
                        id: bucket.id.clone(),
                        label: format!("{} {}", group.name, window_label(&bucket.window)),
                    },
                    // An untouched bucket reports the Unix epoch: it has no
                    // reset pending.
                    resets_at: bucket.reset_time.filter(|time| time.timestamp() > 0),
                    measurements: vec![UsageMeasurement {
                        name: "included_usage".into(),
                        used: (1.0 - remaining) * 100.0,
                        limit: Some(100.0),
                        unit: MeasurementUnit::Percent,
                    }],
                }
            })
        })
        .collect();
    SubscriptionUsage {
        provider: ProviderId::new(PROVIDER_ID),
        account_label: None,
        plan: None,
        subscription_expires_at: None,
        observed_at,
        windows,
    }
}

fn window_label(window: &str) -> &str {
    match window {
        "weekly" => "weekly",
        "5h" => "5h",
        "" => "limit",
        other => other,
    }
}

fn authenticated() -> AuthState {
    AuthState::Authenticated {
        account_label: None,
        account_key: None,
        expires_at: None,
    }
}

#[async_trait]
impl Provider for AgyProvider {
    type VendorUsage = AgyUsage;

    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: ProviderId::new(PROVIDER_ID),
            display_name: "Antigravity".into(),
            capabilities: vec![
                Capability::Authentication,
                Capability::AuthenticationStatus,
                Capability::Logout,
                Capability::UsageQuery,
            ],
        }
    }

    async fn start_auth(&self, _request: AuthStartRequest) -> ProviderResult<AuthChallenge> {
        if self.resolve_binary().is_none() {
            return Err(not_installed());
        }
        Ok(AuthChallenge {
            flow_id: format!("agy-{}", FLOW_SEQUENCE.fetch_add(1, Ordering::Relaxed)),
            method: AuthMethod::SessionImport,
            verification_uri: None,
            user_code: None,
            expires_at: None,
            input: None,
        })
    }

    async fn complete_auth(&self, _request: AuthCompleteRequest) -> ProviderResult<AuthState> {
        self.run_usage().await?;
        Ok(authenticated())
    }

    async fn auth_status(&self) -> ProviderResult<AuthState> {
        Ok(if self.resolve_binary().is_some() {
            authenticated()
        } else {
            AuthState::NotAuthenticated
        })
    }

    async fn logout(&self, _request: LogoutRequest) -> ProviderResult<()> {
        // The sign-in belongs to agy; ullage holds nothing to remove.
        Ok(())
    }

    async fn query(&self, _request: UsageQuery) -> ProviderResult<QueryOutcome<AgyUsage>> {
        Ok(QueryOutcome::Complete {
            data: self.run_usage().await?,
        })
    }

    fn normalize(&self, vendor_usage: AgyUsage) -> ProviderResult<SubscriptionUsage> {
        Ok(normalize_usage(vendor_usage, Utc::now()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"","command":{"name":"usage","data":{"description":"x","groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.25,"reset_time":"2026-12-13T01:15:14Z"},{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.75,"reset_time":"2026-12-07T04:08:43Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}]}]}}}"#;

    #[test]
    fn normalizes_every_bucket_as_used_percent() {
        let usage = normalize_usage(parse_usage(SAMPLE.as_bytes()).unwrap(), Utc::now());
        assert_eq!(usage.windows.len(), 3);

        let weekly = &usage.windows[0];
        assert_eq!(
            weekly.window,
            UsageWindowKind::Other {
                id: "gemini-weekly".into(),
                label: "Gemini Models weekly".into(),
            }
        );
        assert_eq!(weekly.measurements[0].used, 75.0);
        assert_eq!(weekly.measurements[0].limit, Some(100.0));
        assert!(weekly.resets_at.is_some());

        let untouched = &usage.windows[2];
        assert_eq!(untouched.measurements[0].used, 0.0);
        assert_eq!(untouched.resets_at, None);
    }

    #[test]
    fn rejects_failed_status_and_unknown_shape() {
        let failed = r#"{"status":"ERROR","command":{"data":{"groups":[]}}}"#;
        assert!(matches!(
            parse_usage(failed.as_bytes()),
            Err(ProviderError::AuthenticationInvalid { .. })
        ));
        assert!(matches!(
            parse_usage(b"not json"),
            Err(ProviderError::ProtocolIncompatible { .. })
        ));
    }

    #[tokio::test]
    async fn missing_binary_is_not_authenticated() {
        let provider = AgyProvider::with_binary("/nonexistent/agy");
        assert_eq!(
            provider.auth_status().await.unwrap(),
            AuthState::NotAuthenticated
        );
        assert!(matches!(
            provider.query(UsageQuery::default()).await,
            Err(ProviderError::AuthenticationInvalid { .. })
        ));
    }
}
