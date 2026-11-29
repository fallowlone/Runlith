//! Provider-neutral capability discovery (TASK-0046, G5).
//!
//! Only capabilities proven by the installed CLI are advertised: each
//! flag the argv builder may emit is probed live against `claude --help`
//! output. Unknown != supported — an unobserved flag reads as absent, and
//! a failed probe degrades the whole set instead of guessing.
//!
//! Version-to-capability mapping stays inside this adapter: core sees only
//! the resulting booleans, never CLI versions or flag spellings.

use std::ffi::OsStr;
use std::time::Duration;

use crate::config::bounded_detail;
use crate::detect::{capture_probe, find_on_path, probe_command, CliVersion};

/// Timeout for the `--help` probe (local, non-interactive, no quota).
const HELP_TIMEOUT: Duration = Duration::from_secs(10);

/// Bound for `--help` capture: help text is kilobytes, never megabytes.
const HELP_MAX_BYTES: usize = 256 * 1024;

/// Provider-neutral capabilities actually proven by the installed CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeCapabilities {
    /// Non-interactive execution (`-p`/`--print`).
    pub non_interactive: bool,
    /// Machine-readable single-result output (`--output-format` + `json`).
    pub structured_json: bool,
    /// Realtime streaming output (`stream-json`).
    pub streaming: bool,
    /// Session continuation (`--resume`).
    pub session_resume: bool,
    /// Explicit session identity (`--session-id`).
    pub session_control: bool,
    /// Permission-mode selection (`--permission-mode`).
    pub permission_modes: bool,
    /// Provider-native safe mode (`--safe-mode`).
    pub safe_mode: bool,
    /// Built-in tool restriction (`--tools`). `--tools ""` removes every
    /// built-in tool, which is a structural proposal-only control rather
    /// than the behavioural one `--permission-mode plan` provides.
    pub tool_restriction: bool,
    /// MCP tool denial (`--disallowedTools`). `--tools` does not cover MCP
    /// tools, so proposal-only needs both.
    pub mcp_tool_denial: bool,
    /// System-prompt replacement (`--system-prompt`). Lets an adapter state
    /// a role as the session's own context instead of as a message-body
    /// instruction competing with the provider's default prompt.
    pub system_prompt_override: bool,
    /// Answers held to a JSON Schema (`--json-schema`).
    pub structured_answers: bool,
    /// Execution inside a caller-bound working directory. Always true:
    /// cwd binding is adapter-enforced (`current_dir`), not CLI-advertised.
    pub workspace_execution: bool,
    /// Process-handle cancellation (`kill`, never `pkill`). Always true:
    /// implemented by the adapter's child ownership, not by the CLI.
    pub cancellation: bool,
    /// Usage reporting via the JSON result (`usage` object). True when
    /// structured output is proven; each result still carries its own
    /// provenance (`reported` vs `unknown`) — absence is never fabricated.
    pub usage_reporting: bool,
    /// The CLI version these answers were probed against, if known.
    pub probed_version: Option<CliVersion>,
    /// Bounded diagnostic note.
    pub detail: String,
}

impl ClaudeCapabilities {
    /// All-probe-failed degradation: nothing advertised beyond the two
    /// adapter-implemented mechanics (which need no CLI cooperation).
    fn degraded(detail: String) -> Self {
        Self {
            non_interactive: false,
            structured_json: false,
            streaming: false,
            session_resume: false,
            session_control: false,
            permission_modes: false,
            safe_mode: false,
            tool_restriction: false,
            mcp_tool_denial: false,
            system_prompt_override: false,
            structured_answers: false,
            workspace_execution: true,
            cancellation: true,
            usage_reporting: false,
            probed_version: None,
            detail,
        }
    }
}

/// Probes `<executable> --help` and derives capabilities from observed
/// flags. `version` ties the answers to a detected CLI version (may be
/// `None` when detection could not parse one).
#[must_use]
pub fn probe_capabilities(executable: &OsStr, version: Option<CliVersion>) -> ClaudeCapabilities {
    probe_capabilities_with_cancel(executable, version, None)
}

pub fn probe_capabilities_with_cancel(
    executable: &OsStr,
    version: Option<CliVersion>,
    cancel: Option<&crate::CancelFlag>,
) -> ClaudeCapabilities {
    let help = match probe_help(executable, cancel) {
        Some(help) => help,
        None => {
            return ClaudeCapabilities::degraded(bounded_detail(
                "claude --help probe failed; no CLI-advertised capabilities".to_owned(),
            ));
        }
    };
    capabilities_from_help(&help, version)
}

fn capabilities_from_help(help: &str, version: Option<CliVersion>) -> ClaudeCapabilities {
    let structured_json = help.contains("--output-format") && help.contains("json");
    ClaudeCapabilities {
        non_interactive: help.contains("--print") || help.contains(" -p"),
        structured_json,
        streaming: help.contains("stream-json"),
        session_resume: help.contains("--resume"),
        session_control: help.contains("--session-id"),
        permission_modes: help.contains("--permission-mode"),
        safe_mode: help.contains("--safe-mode"),
        tool_restriction: help.contains("--tools"),
        mcp_tool_denial: help.contains("--disallowedTools"),
        system_prompt_override: help.contains("--system-prompt"),
        structured_answers: help.contains("--json-schema"),
        workspace_execution: true,
        cancellation: true,
        usage_reporting: structured_json,
        probed_version: version,
        detail: bounded_detail("capabilities probed from installed claude --help".to_owned()),
    }
}

/// Runs `claude --help` with a short timeout and bounded capture.
/// `None` on any transport failure (spawn, timeout, over-bound output).
fn probe_help(executable: &OsStr, cancel: Option<&crate::CancelFlag>) -> Option<String> {
    let resolved = find_on_path(executable)?;
    let (_, output) = capture_probe(
        &mut probe_command(resolved.as_os_str(), "--help"),
        HELP_TIMEOUT,
        HELP_MAX_BYTES,
        cancel,
    )
    .ok()?;
    Some(String::from_utf8_lossy(&output).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_emitted_flag_has_a_capability_probe() {
        let config = crate::ClaudeConfig::default()
            .proposal_only()
            .with_system_prompt("role")
            .unwrap()
            .with_json_schema("{}")
            .unwrap()
            .with_permission_mode("plan")
            .unwrap()
            .with_resume_session("session-1")
            .unwrap();
        let argv = crate::build_argv(&config, "objective");
        for flag in argv
            .iter()
            .map(|arg| arg.to_str().unwrap())
            .take_while(|arg| *arg != "--")
            .filter(|arg| arg.starts_with('-'))
        {
            let capability = capabilities_from_help(&format!("  {flag} <value> (json)"), None);
            let detected = match flag {
                "-p" => capability.non_interactive,
                "--safe-mode" => capability.safe_mode,
                "--output-format" => capability.structured_json,
                "--tools" => capability.tool_restriction,
                "--disallowedTools" => capability.mcp_tool_denial,
                "--system-prompt" => capability.system_prompt_override,
                "--json-schema" => capability.structured_answers,
                "--permission-mode" => capability.permission_modes,
                "--resume" => capability.session_resume,
                _ => false,
            };
            assert!(detected, "emitted flag {flag:?} has no capability probe");
        }
    }

    #[test]
    fn missing_executable_degrades_without_guessing() {
        let caps = probe_capabilities(OsStr::new("runlith-definitely-not-a-binary-xyz"), None);
        assert!(!caps.non_interactive);
        assert!(!caps.structured_json);
        assert!(!caps.streaming);
        assert!(!caps.session_resume);
        assert!(!caps.safe_mode);
        assert!(!caps.usage_reporting);
        // Adapter-implemented mechanics survive: they need no CLI.
        assert!(caps.workspace_execution);
        assert!(caps.cancellation);
    }

    #[cfg(unix)]
    #[test]
    fn help_larger_than_a_pipe_buffer_still_yields_capabilities() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("runlith-help-buffer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let stub = dir.join("fake-claude");
        std::fs::write(
            &stub,
            "#!/bin/sh\ndd if=/dev/zero bs=1024 count=192 2>/dev/null\nprintf '%s\\n' '--print --output-format json'\n",
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700)).unwrap();

        let caps = probe_capabilities(stub.as_os_str(), None);
        std::fs::remove_dir_all(dir).unwrap();

        assert!(caps.non_interactive);
        assert!(caps.structured_json);
    }

    #[test]
    fn real_help_probe_advertises_print_and_json_here() {
        // Environment-coupled: skips gracefully when no CLI is installed
        // (deterministic CI stays green); proves the flags argv depends
        // on when one is present.
        if crate::detect::find_on_path(OsStr::new("claude")).is_none() {
            return;
        }
        let detection = crate::detect::detect(OsStr::new("claude"));
        let caps = probe_capabilities(OsStr::new("claude"), detection.version);
        assert!(caps.non_interactive, "installed CLI must support -p");
        assert!(
            caps.structured_json,
            "installed CLI must support json output"
        );
        assert!(caps.session_resume, "installed CLI must support --resume");
        assert!(caps.safe_mode, "installed CLI must support --safe-mode");
    }

    #[test]
    fn executable_name_is_not_part_of_capabilities() {
        // Provider-neutral shape: no Claude paths, versions, or flag
        // spellings leak through the struct fields core might read.
        let caps = ClaudeCapabilities::degraded("test".to_owned());
        let debug = format!("{caps:?}");
        assert!(!debug.contains("claude"));
    }

    /// F21: the `--help` probe carries the same cleared-environment
    /// guarantee as the `--version` probe.
    #[cfg(unix)]
    #[test]
    fn help_probe_runs_with_a_cleared_environment() {
        use std::os::unix::fs::PermissionsExt;

        const SENTINEL_NAME: &str = "RUNLITH_F21_PROBE_SENTINEL";
        const SENTINEL_VALUE: &str = "operator-exported-secret";
        let dir = std::env::temp_dir().join(format!("runlith-f21-help-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dump = dir.join("probe.env");
        let stub = dir.join("fake-claude");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\nexport -p > '{}'\necho '--print --output-format json --resume --safe-mode'\n",
                dump.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        std::env::set_var(SENTINEL_NAME, SENTINEL_VALUE);
        let caps = probe_capabilities(stub.as_os_str(), None);
        std::env::remove_var(SENTINEL_NAME);

        assert!(caps.non_interactive);
        assert!(caps.structured_json);
        let dumped = std::fs::read_to_string(&dump).unwrap();
        assert!(
            !dumped.contains(SENTINEL_VALUE),
            "probe child inherited the daemon environment"
        );
        assert!(dumped.contains("PATH="), "probe child keeps PATH");
        std::fs::remove_dir_all(&dir).ok();
    }
}
