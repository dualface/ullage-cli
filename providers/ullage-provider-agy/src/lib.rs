//! Antigravity CLI (`agy`) quota polling.
//!
//! `agy` exposes no API that ullage could call with a credential of its own:
//! quota comes from `agy usage --json`, either directly or through the
//! `agy-accounts` poller. The provider never handles the sign-in token.
//!
//! One ullage account maps to one executable name. A multi-account setup that
//! keeps each sign-in behind its own launcher (for example `agy-1` and `agy-2`
//! symlinks in `~/.local/bin`) registers one ullage account per launcher; the
//! name is the only thing stored. An account with no stored name falls back to
//! the plain `agy` lookup.

mod accounts;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use ullage_auth::{
    AuthChallenge, AuthCompleteRequest, AuthInputRequest, AuthMethod, AuthStartRequest, AuthState,
    Credential, CredentialError, CredentialKey, CredentialStore, LogoutRequest, SecretValue,
};
use ullage_core::{
    Capability, MeasurementUnit, Provider, ProviderDescriptor, ProviderError, ProviderId,
    ProviderResult, QueryOutcome, SubscriptionUsage, UsageMeasurement, UsageQuery, UsageWindow,
    UsageWindowKind,
};

pub const PROVIDER_ID: &str = "agy";
/// Overrides the `agy` executable, for daemons whose PATH lacks it.
pub const BINARY_ENV: &str = "ULLAGE_AGY_BIN";
const DEFAULT_BINARY_NAME: &str = "agy";
/// Credential field holding the executable name chosen at sign-in.
const BINARY_FIELD: &str = "binary";
/// Longest executable name accepted at sign-in.
const MAX_BINARY_NAME_LEN: usize = 64;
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
    #[serde(skip)]
    pub observed_at: Option<DateTime<Utc>>,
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
    credentials: Option<(Arc<CredentialStore>, CredentialKey)>,
}

impl AgyProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// Uses a fixed executable instead of the PATH lookup.
    pub fn with_binary(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: Some(binary.into()),
            credentials: None,
        }
    }

    /// Binds the instance to one ullage account, whose chosen executable name
    /// lives in `credentials`.
    pub fn with_store_for_account(
        credentials: Arc<CredentialStore>,
        account_id: &str,
    ) -> ProviderResult<Self> {
        let key = CredentialKey::new(PROVIDER_ID, account_id).map_err(credential_error)?;
        Ok(Self {
            binary: None,
            credentials: Some((credentials, key)),
        })
    }

    /// The executable name stored for this account, if it ever signed in with
    /// one.
    fn stored_name(&self) -> ProviderResult<Option<String>> {
        let Some((store, key)) = &self.credentials else {
            return Ok(None);
        };
        let stored = match store.get(key) {
            Ok(stored) => stored,
            Err(CredentialError::NotFound) => return Ok(None),
            Err(error) => return Err(credential_error(error)),
        };
        let name = stored
            .credential()
            .get(BINARY_FIELD)
            .and_then(|value| String::from_utf8(value.expose().to_vec()).ok())
            .filter(|name| valid_binary_name(name))
            .ok_or_else(|| credential_error(CredentialError::CorruptCredential))?;
        Ok(Some(name))
    }

    /// Finds the executable this account should run.
    fn resolve_binary(&self) -> ProviderResult<Option<PathBuf>> {
        if let Some(binary) = &self.binary {
            return Ok(binary.is_file().then(|| binary.clone()));
        }
        if let Some(name) = self.stored_name()? {
            return Ok(find_named(&name));
        }
        Ok(resolve_default_binary())
    }

    async fn run_usage(&self) -> ProviderResult<AgyUsage> {
        let binary = self.resolve_binary()?.ok_or_else(not_installed)?;
        run_usage_with(binary).await
    }
}

async fn run_usage_with(binary: PathBuf) -> ProviderResult<AgyUsage> {
    let (binary, account) = match accounts::launcher(&binary) {
        Some((target, account)) => (target, Some(account)),
        None => (binary, None),
    };
    let mut command = tokio::process::Command::new(binary);
    if account.is_some() {
        // A poller started under systemd's NoNewPrivileges could never mount
        // the accounts. Only read results from the user's existing poller.
        command.env("AGY_ACCOUNTS_NO_AUTOSTART", "1");
    }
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
        let detail = String::from_utf8_lossy(&output.stderr)
            .replace(ullage_core::is_unsafe_identity_character, " ");
        let message = format!("agy usage exited with {}: {}", output.status, detail.trim());
        return Err(if account.is_some() {
            ProviderError::Network { message }
        } else {
            ProviderError::AuthenticationInvalid { message }
        });
    }
    if let Some(account) = account {
        return accounts::parse_report(&output.stdout, account, Utc::now());
    }
    parse_usage(&output.stdout)
}

/// The default lookup: the `ULLAGE_AGY_BIN` override, then plain `agy`.
fn resolve_default_binary() -> Option<PathBuf> {
    if let Some(binary) = std::env::var_os(BINARY_ENV).filter(|value| !value.is_empty()) {
        let binary = PathBuf::from(binary);
        return binary.is_file().then_some(binary);
    }
    find_named(DEFAULT_BINARY_NAME)
}

/// Looks `name` up on PATH, then in `~/.local/bin`.
fn find_named(name: &str) -> Option<PathBuf> {
    let file_name = executable_file_name(name);
    let mut candidates: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    // A daemon started by a service manager often runs without the user's
    // shell PATH, while the agy installer targets ~/.local/bin.
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(Path::new(&home).join(".local/bin"));
    }
    candidates
        .into_iter()
        .map(|dir| dir.join(&file_name))
        .find(|candidate| candidate.is_file())
}

fn executable_file_name(name: &str) -> String {
    if cfg!(windows) && !name.ends_with(".exe") {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }
}

/// A bare file name, never a path: the name comes from a client request, so
/// it must not be able to point the daemon at an arbitrary location.
fn valid_binary_name(name: &str) -> bool {
    name.len() <= MAX_BINARY_NAME_LEN
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn not_installed() -> ProviderError {
    ProviderError::AuthenticationInvalid {
        message: format!("agy executable not found; install agy or set {BINARY_ENV}"),
    }
}

fn credential_error(error: CredentialError) -> ProviderError {
    ProviderError::ProtocolIncompatible {
        message: error.provider_message("agy credential storage is unavailable or invalid"),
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
        observed_at: usage.observed_at.unwrap_or(observed_at),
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

fn authenticated(name: Option<&str>) -> AuthState {
    AuthState::Authenticated {
        account_label: name.map(str::to_owned),
        account_key: name.map(str::to_owned),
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
        // Only an account bound to a store can remember a chosen name, so
        // only it asks for one.
        let input = self.credentials.is_some().then(|| {
            AuthInputRequest::visible(format!(
                "the name of the agy executable, such as agy-2 ({DEFAULT_BINARY_NAME} for the default)"
            ))
        });
        if input.is_none() && self.resolve_binary()?.is_none() {
            return Err(not_installed());
        }
        Ok(AuthChallenge {
            flow_id: format!("agy-{}", FLOW_SEQUENCE.fetch_add(1, Ordering::Relaxed)),
            method: AuthMethod::SessionImport,
            verification_uri: None,
            user_code: None,
            expires_at: None,
            input,
        })
    }

    async fn complete_auth(&self, request: AuthCompleteRequest) -> ProviderResult<AuthState> {
        let Some((store, key)) = &self.credentials else {
            self.run_usage().await?;
            return Ok(authenticated(None));
        };
        let name = request
            .authorization_code
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(DEFAULT_BINARY_NAME);
        if !valid_binary_name(name) {
            return Err(ProviderError::AuthenticationInvalid {
                message: "the agy executable must be a bare file name such as agy-2".into(),
            });
        }
        let binary = find_named(name).ok_or_else(|| ProviderError::AuthenticationInvalid {
            message: format!("{name} was not found on PATH or in ~/.local/bin"),
        })?;
        run_usage_with(binary).await?;
        let mut credential = Credential::new();
        credential
            .insert(BINARY_FIELD, SecretValue::new(name.as_bytes().to_vec()))
            .map_err(credential_error)?;
        store.set(key, credential).map_err(credential_error)?;
        Ok(authenticated(Some(name)))
    }

    async fn auth_status(&self) -> ProviderResult<AuthState> {
        if let Some(name) = self.stored_name()? {
            return Ok(if find_named(&name).is_some() {
                authenticated(Some(&name))
            } else {
                AuthState::Invalid {
                    reason: format!("{name} was not found on PATH or in ~/.local/bin"),
                    account_key: Some(name),
                }
            });
        }
        Ok(if self.resolve_binary()?.is_some() {
            authenticated(None)
        } else {
            AuthState::NotAuthenticated
        })
    }

    async fn logout(&self, _request: LogoutRequest) -> ProviderResult<()> {
        // The sign-in belongs to agy; ullage only forgets the chosen name.
        if let Some((store, key)) = &self.credentials {
            match store.delete(key) {
                Ok(()) | Err(CredentialError::NotFound) => {}
                Err(error) => return Err(credential_error(error)),
            }
        }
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

    #[test]
    fn binary_names_are_bare_file_names() {
        for good in ["agy", "agy-2", "agy_work.3"] {
            assert!(valid_binary_name(good), "{good}");
        }
        for bad in ["", "-agy", ".agy", "..", "a/b", "/bin/agy", "a b", "agy\n"] {
            assert!(!valid_binary_name(bad), "{bad:?}");
        }
    }

    #[cfg(unix)]
    mod accounts {
        use std::os::unix::fs::PermissionsExt;

        use ullage_auth::{FileFallbackOptions, FileStore};

        use super::*;

        const FAKE_USAGE: &str = "#!/bin/sh\necho '{\"status\":\"SUCCESS\",\"command\":{\"data\":{\"groups\":[{\"name\":\"G\",\"buckets\":[{\"id\":\"b\",\"window\":\"5h\",\"remaining_fraction\":0.5,\"reset_time\":null}]}]}}}'\n";

        fn store(dir: &Path) -> Arc<CredentialStore> {
            let options = FileFallbackOptions::new(dir.join("vault")).unwrap();
            Arc::new(CredentialStore::new(FileStore::new(options).unwrap()))
        }

        /// A fake launcher in a temp dir, which is put on PATH by the caller.
        fn install_fake(dir: &Path, name: &str) {
            let path = dir.join(name);
            std::fs::write(&path, FAKE_USAGE).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn complete(name: &str) -> AuthCompleteRequest {
            AuthCompleteRequest {
                flow_id: "agy-1".into(),
                authorization_code: Some(name.into()),
                redirect_uri: None,
            }
        }

        #[tokio::test]
        async fn custom_name_is_stored_per_account_and_queried() {
            let dir = tempfile::tempdir().unwrap();
            install_fake(dir.path(), "agy-test-2");
            let store = store(dir.path());
            // SAFETY: this is the only test that touches the environment, and
            // the others never read PATH.
            unsafe { std::env::set_var("PATH", dir.path()) };

            let provider = AgyProvider::with_store_for_account(store.clone(), "acct-2").unwrap();
            let challenge = provider
                .start_auth(AuthStartRequest::default())
                .await
                .unwrap();
            assert!(challenge.input.is_some());

            let state = provider
                .complete_auth(complete("agy-test-2"))
                .await
                .unwrap();
            assert_eq!(
                state,
                AuthState::Authenticated {
                    account_label: Some("agy-test-2".into()),
                    account_key: Some("agy-test-2".into()),
                    expires_at: None,
                }
            );

            // A fresh instance for the same account reads the stored name.
            let again = AgyProvider::with_store_for_account(store.clone(), "acct-2").unwrap();
            let QueryOutcome::Complete { data } = again.query(UsageQuery::default()).await.unwrap()
            else {
                panic!("expected a complete outcome");
            };
            assert_eq!(data.groups[0].buckets[0].remaining_fraction, 0.5);

            // Another account has no stored name and does not inherit it.
            let other = AgyProvider::with_store_for_account(store.clone(), "acct-3").unwrap();
            assert_eq!(other.stored_name().unwrap(), None);

            again.logout(LogoutRequest::default()).await.unwrap();
            assert_eq!(again.stored_name().unwrap(), None);
        }

        #[tokio::test]
        async fn rejects_paths_and_missing_names() {
            let dir = tempfile::tempdir().unwrap();
            let provider = AgyProvider::with_store_for_account(store(dir.path()), "acct").unwrap();
            for bad in ["/bin/sh", "../agy", "agy-does-not-exist-xyz"] {
                assert!(matches!(
                    provider.complete_auth(complete(bad)).await,
                    Err(ProviderError::AuthenticationInvalid { .. })
                ));
            }
            assert_eq!(provider.stored_name().unwrap(), None);
        }
    }
}
