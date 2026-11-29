//! Pre-launch authentication state for the Claude CLI (providers.md §9a).
//!
//! Authentication is a precondition verified before a launch, never a
//! failure discovered during one. The probe obeys the §2 detection
//! discipline: one fixed executable, fixed argv, no shell, stdin closed,
//! bounded capture, short timeout. It answers from local state, consumes no
//! quota, and can never present an interactive prompt.
//!
//! This observes *that* the provider is signed in, never *what* it is signed
//! in with: the parsed field is a boolean, and no other field is read.
//! Credentials are not read, persisted, logged, forwarded, or repaired (§7).

use std::ffi::{OsStr, OsString};
use std::time::Duration;

use crate::config::bounded_detail;
use crate::detect::{capture_probe, find_on_path, probe_command};
use crate::json::parse_json;

/// Timeout for the auth-state probe: the CLI answers from local state, so
/// anything slower is a broken backend rather than a slow one.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Bound for probe stdout: a small status object, never a dump.
const PROBE_MAX_BYTES: usize = 8192;

/// Fixed argv. Never a login, never a mutation, never interactive.
const PROBE_ARGV: [&str; 2] = ["auth", "status"];

/// Accepted provider-neutral authentication vocabulary (providers.md §9a) —
/// exactly these states, no additions, no removals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthenticationState {
    /// The provider reports a usable signed-in identity.
    Authenticated,
    /// The provider reports no signed-in identity.
    Unauthenticated,
    /// Neither could be established. Not permission to proceed.
    Unknown,
}

impl AuthenticationState {
    /// Stable machine-readable name (the providers.md §9a vocabulary).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Authenticated => "AUTHENTICATED",
            Self::Unauthenticated => "UNAUTHENTICATED",
            Self::Unknown => "UNKNOWN",
        }
    }

    /// Whether a launch requiring authentication may proceed. `Unknown`
    /// refuses like `Unauthenticated`: an unestablished state is not consent.
    #[must_use]
    pub const fn permits_launch(self) -> bool {
        matches!(self, Self::Authenticated)
    }
}

/// Observed authentication state plus a bounded operator-facing note.
#[derive(Debug, Clone)]
pub struct Authentication {
    /// The observed state.
    pub state: AuthenticationState,
    /// Bounded diagnostic (never a credential, never a transcript).
    pub detail: String,
}

impl Authentication {
    /// The refusal text for a launch blocked on authentication. It names the
    /// operator action, because the runtime never performs a login itself.
    #[must_use]
    pub fn refusal(&self) -> String {
        bounded_detail(format!(
            "provider authentication required ({}): {}; run `claude auth login` \
             in an interactive terminal, then retry",
            self.state.as_str(),
            self.detail
        ))
    }
}

/// Runs `<executable> auth status` and classifies the outcome.
///
/// `executable` may be a bare name (resolved via [`find_on_path`]) or an
/// explicit path. A missing executable is [`AuthenticationState::Unknown`]
/// rather than `Unauthenticated`: absence of the CLI is an installation fact
/// that [`crate::detect`] owns, and this probe must not claim to have
/// observed a signed-out identity it never asked.
#[must_use]
pub fn probe_authentication(executable: &OsStr) -> Authentication {
    probe_authentication_with_cancel(executable, None)
}

pub fn probe_authentication_with_cancel(
    executable: &OsStr,
    cancel: Option<&crate::CancelFlag>,
) -> Authentication {
    let Some(resolved) = find_on_path(executable) else {
        return Authentication {
            state: AuthenticationState::Unknown,
            detail: bounded_detail(format!(
                "claude executable not found: {}",
                executable.to_string_lossy()
            )),
        };
    };
    match probe(&resolved.into_os_string(), cancel) {
        Ok(observed) => observed,
        Err(detail) => Authentication {
            state: AuthenticationState::Unknown,
            detail,
        },
    }
}

/// Maps probe stdout onto the §9a vocabulary. Only `loggedIn` is read.
fn classify(raw: &str) -> Authentication {
    let Ok(json) = parse_json(raw) else {
        return Authentication {
            state: AuthenticationState::Unknown,
            detail: bounded_detail("claude auth probe output was not JSON".to_owned()),
        };
    };
    match json.get("loggedIn").and_then(crate::json::Json::as_bool) {
        Some(true) => Authentication {
            state: AuthenticationState::Authenticated,
            detail: bounded_detail("claude CLI reports a signed-in identity".to_owned()),
        },
        Some(false) => Authentication {
            state: AuthenticationState::Unauthenticated,
            detail: bounded_detail("claude CLI reports no signed-in identity".to_owned()),
        },
        None => Authentication {
            state: AuthenticationState::Unknown,
            detail: bounded_detail(
                "claude auth probe output carried no usable loggedIn field".to_owned(),
            ),
        },
    }
}

/// Bounded, non-interactive capture of the probe's stdout.
fn probe(
    executable: &OsString,
    cancel: Option<&crate::CancelFlag>,
) -> Result<Authentication, String> {
    let mut command = probe_command(executable, PROBE_ARGV[0]);
    command.arg(PROBE_ARGV[1]);
    for name in [
        "HOME",
        "USER",
        "LOGNAME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let (status, output) = capture_probe(&mut command, PROBE_TIMEOUT, PROBE_MAX_BYTES, cancel)
        .map_err(|error| bounded_detail(format!("claude auth probe failed: {error}")))?;
    let observed = classify(String::from_utf8_lossy(&output).trim());
    if status.success()
        || (status.code() == Some(1) && observed.state == AuthenticationState::Unauthenticated)
    {
        return Ok(observed);
    }
    Err("claude auth probe exited non-zero; state not established".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn auth_probe_ignores_ambient_credentials() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD_FIXTURE: &str = "RUNLITH_AUTH_PROBE_TEST_EXECUTABLE";
        if let Some(path) = std::env::var_os(CHILD_FIXTURE) {
            assert_eq!(
                probe_authentication(&path).state,
                AuthenticationState::Authenticated
            );
            return;
        }
        let root = std::env::temp_dir().join(format!("runlith-auth-probe-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let executable = root.join("claude-fixture");
        std::fs::write(&executable, b"#!/bin/sh\n[ \"$1\" = auth ] && [ \"$2\" = status ] || exit 2\nif [ -n \"${AWS_SECRET_ACCESS_KEY+x}${ANTHROPIC_API_KEY+x}${CLAUDE_CODE_OAUTH_TOKEN+x}\" ] || [ -z \"$HOME\" ]; then\n printf '{\"loggedIn\":false}'\nelse\n printf '{\"loggedIn\":true}'\nfi\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "authentication::tests::auth_probe_ignores_ambient_credentials",
                "--nocapture",
            ])
            .env(CHILD_FIXTURE, &executable)
            .env("AWS_SECRET_ACCESS_KEY", "synthetic-probe-key")
            .env("ANTHROPIC_API_KEY", "synthetic-probe-key")
            .env("CLAUDE_CODE_OAUTH_TOKEN", "synthetic-probe-token")
            .output()
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[test]
    fn signed_in_state_permits_launch_and_others_refuse() {
        assert!(AuthenticationState::Authenticated.permits_launch());
        assert!(!AuthenticationState::Unauthenticated.permits_launch());
        // An unestablished state is not consent: this is the whole point of
        // verifying before launch rather than discovering during one.
        assert!(!AuthenticationState::Unknown.permits_launch());
    }

    #[test]
    fn classify_reads_only_the_signed_in_flag() {
        assert_eq!(
            classify(r#"{"loggedIn":true,"authMethod":"claude.ai"}"#).state,
            AuthenticationState::Authenticated
        );
        assert_eq!(
            classify(r#"{"loggedIn":false,"authMethod":"none"}"#).state,
            AuthenticationState::Unauthenticated
        );
        assert_eq!(
            classify(r#"{"authMethod":"claude.ai"}"#).state,
            AuthenticationState::Unknown,
            "a missing flag is unestablished, never a signed-in assumption"
        );
        assert_eq!(
            classify("Not logged in · Please run /login").state,
            AuthenticationState::Unknown,
            "non-JSON output is unestablished, not a parsed verdict"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_json_signed_out_result_is_recognized_when_auth_status_exits_one() {
        use std::os::unix::fs::PermissionsExt;
        let root =
            std::env::temp_dir().join(format!("runlith-auth-status-exit-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let executable = root.join("claude");
        let mut results = Vec::new();
        for (json, exit) in [
            (r#"{"loggedIn":false}"#, 1),
            (r#"{"loggedIn":true}"#, 1),
            (r#"{"loggedIn":false}"#, 2),
        ] {
            std::fs::write(
                &executable,
                format!("#!/bin/sh\nprintf '%s' '{json}'\nexit {exit}\n"),
            )
            .unwrap();
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
            results.push(probe_authentication(executable.as_os_str()).state);
        }
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(
            results,
            [
                AuthenticationState::Unauthenticated,
                AuthenticationState::Unknown,
                AuthenticationState::Unknown,
            ]
        );
    }

    #[test]
    fn classified_state_never_carries_credential_material() {
        // The probe output of a real signed-in CLI includes account
        // identifiers. None of them may reach the detail an operator sees.
        let raw = r#"{"loggedIn":true,"authMethod":"claude.ai",
            "email":"person@example.invalid","orgId":"org-secret-identifier"}"#;
        let observed = classify(raw);
        assert_eq!(observed.state, AuthenticationState::Authenticated);
        assert!(!observed.detail.contains("example.invalid"));
        assert!(!observed.detail.contains("org-secret-identifier"));
        assert!(!observed.refusal().contains("org-secret-identifier"));
    }

    #[test]
    fn missing_executable_is_unestablished_not_signed_out() {
        let observed = probe_authentication(OsStr::new("claude-not-installed-anywhere"));
        assert_eq!(
            observed.state,
            AuthenticationState::Unknown,
            "absence of the CLI is an installation fact detect() owns"
        );
    }

    #[test]
    fn refusal_names_the_operator_action() {
        let refusal = Authentication {
            state: AuthenticationState::Unauthenticated,
            detail: "claude CLI reports no signed-in identity".to_owned(),
        }
        .refusal();
        assert!(refusal.contains("UNAUTHENTICATED"));
        assert!(
            refusal.contains("claude auth login"),
            "the runtime never logs in itself, so the refusal must say who does: {refusal}"
        );
    }
}
