//! Generic workspace persistence for the mux.
//!
//! The session format deliberately knows nothing about Claude, Codex or any
//! other agent.  A pane carries its original spawn argv/cwd/env, its user vars
//! and its title.  Agent integrations communicate through user vars:
//!
//! * `agent.restore_argv` - JSON array; a complete replacement command used on
//!   restore.  This var is host-only: OSC 1337 cannot set `agent.*` names, so
//!   untrusted terminal output cannot inject a command.
//! * `agent.shutdown`     - non-empty means close-agent-sessions should target it
//!
//! `agent.resume_args` is obsolete.  It was appended to the original spawn
//! argv, which sent the arguments to shell wrappers instead of the agent; it is
//! ignored on restore (with a warning) so old snapshots stay readable.
//!
//! The session file still has an `env` field for format compatibility, but
//! spawn-info env is not captured today, so it is always empty.
//!
//! This keeps the native implementation reusable for any terminal program.
//!
//! Version 3 records the active workspace and local domain alongside each pane's
//! pre-fixup command. Version 2 layouts and version 1 single-pane tabs are still
//! readable. Their already-adapted commands replay in the host domain.

use crate::domain::SplitSource;
use crate::localpane::LocalPane;
use crate::pane::{CachePolicy, Pane, PaneId};
use crate::tab::{SplitDirection, SplitRequest, SplitSize, Tab, TabLayoutNode, TabZone};
use crate::window::WindowId;
use crate::Mux;
use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use config::keyassignment::SpawnTabDomain;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wezterm_term::TerminalSize;

pub const AGENT_RESTORE_ARGV: &str = "agent.restore_argv";
/// Obsolete append-style resume variable; ignored on restore.
pub const AGENT_RESUME_ARGS: &str = "agent.resume_args";
pub const AGENT_SHUTDOWN: &str = "agent.shutdown";
pub const AGENT_NAME: &str = "agent.name";
const AGENT_SESSION_ID: &str = "agent.session_id";
const AGENT_TITLE: &str = "agent.title";
pub const AGENT_MODEL: &str = "agent.model";
pub const AGENT_MODEL_ID: &str = "agent.model_id";
pub const AGENT_EFFORT: &str = "agent.effort";
const SESSION_VERSION: u32 = 3;
const HOST_DOMAIN: &str = "local";
const MAX_RESTORE_DIAGNOSTICS: usize = 16;
/// Minimum spacing between consecutive `agent.restore_argv` pane spawns.
/// Prevents simultaneous restored agents (notably `agy`, whose default log
/// filename has 1-second resolution and no PID) from clobbering the same log
/// file, contending on its SQLite search index, and lockstepping periodic
/// background API polls.
pub(crate) const AGENT_RESTORE_STAGGER: Duration = Duration::from_millis(1500);
/// Upper bound on total stagger delay in one `restore_workspace` call so
/// large workspaces stay safely below the default 60s mux client read timeout.
pub(crate) const MAX_AGENT_RESTORE_STAGGER_TOTAL: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SpawnInfo {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub domain: String,
    pub skip_domain_fixup: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PaneState {
    pub cwd: Option<String>,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    // Legacy commands that already passed through domain fixup still need to
    // bypass it when saved again in the current format.
    #[serde(default, skip_serializing_if = "is_false")]
    pub skip_domain_fixup: bool,
    #[serde(default)]
    pub user_vars: BTreeMap<String, String>,
}

/// Pane layout for version 2 sessions.  `Leaf` indexes into `TabState.panes`,
/// which is stored in preorder: the first/left/top subtree before the
/// second/right/bottom one, matching the order in which restore spawns panes.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum LayoutNode {
    Leaf(usize),
    Split {
        direction: SplitDirection,
        first_size: TerminalSize,
        second_size: TerminalSize,
        first: Box<LayoutNode>,
        second: Box<LayoutNode>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TabState {
    pub title: String,
    /// Version 1's single-pane form.  Version 2 writes `panes` instead; the
    /// field stays optional so old snapshots keep parsing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<PaneState>,
    /// Every pane in the tab, in layout preorder.
    #[serde(default)]
    pub panes: Vec<PaneState>,
    /// Absent for a single-pane tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<LayoutNode>,
    /// Index into `panes` of the active pane.  When `zoomed` is set this is
    /// the zoomed pane, because zoom is what the viewer sees.
    #[serde(default)]
    pub active_pane: usize,
    /// Whether the active pane was zoomed when saved.
    #[serde(default, skip_serializing_if = "is_false")]
    pub zoomed: bool,
    /// Logical tab bar zone (Pinned / Normal / Shelved).
    #[serde(default, skip_serializing_if = "TabZone::is_normal")]
    pub zone: TabZone,
    /// Stable pin identifier when `zone == TabZone::Pinned`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_id: Option<String>,
    /// Optional Chrome-style tab group identifier (only valid when `zone == TabZone::Normal`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// Optional tab metadata (for example tab color mark).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: BTreeMap<String, String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WindowState {
    pub workspace: String,
    pub active_tab: usize,
    pub tabs: Vec<TabState>,
    /// Chrome-style tab groups in this window, in tab bar order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<crate::tab::TabGroup>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionState {
    pub version: u32,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_workspace: Option<String>,
    #[serde(default)]
    pub windows: Vec<WindowState>,
}

#[derive(Clone, Debug)]
pub struct SaveSummary {
    pub path: PathBuf,
    pub windows: usize,
    pub tabs: usize,
    pub panes: usize,
    /// Panes that could not be represented because they have no local spawn
    /// command (for example ssh or tmux client panes).
    pub skipped: usize,
}

#[derive(Clone, Debug, Default)]
pub struct RestoreSummary {
    pub windows: usize,
    pub tabs: usize,
    pub failed: usize,
    pub panes: usize,
    pub failed_panes: usize,
    pub replaced: bool,
    pub diagnostics: Vec<String>,
}

impl RestoreSummary {
    fn report(&mut self, detail: String) {
        log::warn!("restore workspace: {detail}");
        if self.diagnostics.len() < MAX_RESTORE_DIAGNOSTICS {
            let detail = detail.replace(['\r', '\n', '\x1b'], " ");
            self.diagnostics.push(detail.chars().take(512).collect());
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CloseSummary {
    pub closed: usize,
    pub remaining: usize,
}

impl SessionState {
    pub fn new() -> Self {
        Self {
            version: SESSION_VERSION,
            created_at: Utc::now().to_rfc3339(),
            active_workspace: None,
            windows: Vec::new(),
        }
    }
}

pub fn default_workspace_path() -> PathBuf {
    config::DATA_DIR.join("workspace.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv_of(command: &RestoreCommand) -> Vec<String> {
        command
            .command
            .get_argv()
            .iter()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect::<Vec<_>>()
    }

    fn pane_with_vars(argv: &[&str], vars: &[(&str, &str)]) -> PaneState {
        PaneState {
            cwd: Some("/tmp".to_string()),
            argv: argv.iter().map(|arg| arg.to_string()).collect(),
            env: BTreeMap::new(),
            title: "agent".to_string(),
            domain: None,
            skip_domain_fixup: false,
            user_vars: vars
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
        }
    }

    #[test]
    fn resolve_restore_cwd_walks_up_deleted_subdir() {
        let dir = tempfile::tempdir().unwrap();
        let existing_root = dir.path().join("repo");
        std::fs::create_dir_all(&existing_root).unwrap();
        let missing = existing_root.join(".worktrees").join("deleted-branch");

        let mut pane = pane_with_vars(&["zsh"], &[]);
        pane.cwd = Some(missing.to_string_lossy().into_owned());
        let resolved = resolve_restore_cwd(&pane).unwrap();
        assert_eq!(PathBuf::from(resolved), existing_root);

        // Non-host domain preserves its cwd verbatim without probing host fs.
        let mut wsl_pane = pane.clone();
        wsl_pane.domain = Some("WSL:Ubuntu".to_string());
        assert_eq!(
            resolve_restore_cwd(&wsl_pane).as_deref(),
            Some(missing.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn synthesize_foreground_agent_vars_captures_unhooked_agy_codex_claude() {
        let agy_info = procinfo::LocalProcessInfo {
            pid: 1,
            ppid: 0,
            name: "agy".to_string(),
            executable: PathBuf::from("/home/sean/.local/bin/agy"),
            argv: vec![
                "agy".to_string(),
                "--dangerously-skip-permissions".to_string(),
                "--model".to_string(),
                "Gemini Neon (High)".to_string(),
                "--conversation".to_string(),
                "conv-99".to_string(),
                "-c".to_string(),
                "ignored prompt".to_string(),
            ],
            cwd: PathBuf::from("/tmp"),
            status: procinfo::LocalProcessStatus::Run,
            start_time: 0,
            #[cfg(windows)]
            console: 0,
            children: HashMap::new(),
        };
        let vars = synthesize_foreground_agent_vars(&agy_info).unwrap();
        assert_eq!(vars.get(AGENT_NAME).map(String::as_str), Some("agy"));
        assert_eq!(vars.get(AGENT_SESSION_ID).map(String::as_str), Some("conv-99"));
        assert_eq!(vars.get(AGENT_SHUTDOWN).map(String::as_str), Some("1"));
        let parsed: Vec<String> =
            serde_json::from_str(vars.get(AGENT_RESTORE_ARGV).unwrap()).unwrap();
        assert_eq!(
            parsed,
            vec![
                "agy",
                "--dangerously-skip-permissions",
                "--model",
                "Gemini Neon (High)",
                "--conversation",
                "conv-99",
            ]
        );

        // Fresh agy without --conversation yet still restores agy with its flags.
        let fresh_agy = procinfo::LocalProcessInfo {
            argv: vec![
                "agy".to_string(),
                "--dangerously-skip-permissions".to_string(),
            ],
            ..agy_info.clone()
        };
        let fresh_vars = synthesize_foreground_agent_vars(&fresh_agy).unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<String>>(fresh_vars.get(AGENT_RESTORE_ARGV).unwrap())
                .unwrap(),
            vec!["agy", "--dangerously-skip-permissions"]
        );
        assert!(!fresh_vars.contains_key(AGENT_SESSION_ID));

        // Plain zsh returns None.
        let zsh_info = procinfo::LocalProcessInfo {
            name: "zsh".to_string(),
            executable: PathBuf::from("/usr/bin/zsh"),
            argv: vec!["zsh".to_string(), "-i".to_string()],
            ..agy_info
        };
        assert!(synthesize_foreground_agent_vars(&zsh_info).is_none());
    }

    #[test]
    fn augment_restore_path_prepends_existing_user_bin_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let local_bin = dir.path().join(".local").join("bin");
        let cargo_bin = dir.path().join(".cargo").join("bin");
        std::fs::create_dir_all(&local_bin).unwrap();
        std::fs::create_dir_all(&cargo_bin).unwrap();

        let minimal = std::env::join_paths(["/usr/bin", "/bin"]).unwrap();
        let enriched = augment_restore_path(Some(&minimal), Some(dir.path())).unwrap();
        let parts: Vec<PathBuf> = std::env::split_paths(&enriched).collect();
        assert_eq!(parts[0], local_bin);
        assert_eq!(parts[1], cargo_bin);

        // Idempotent when already present.
        let again = augment_restore_path(Some(&enriched), Some(dir.path())).unwrap();
        assert_eq!(again, enriched);
    }

    #[test]
    fn restore_argv_replaces_the_command() {
        let pane = pane_with_vars(
            &["zsh", "-i"],
            &[(
                AGENT_RESTORE_ARGV,
                r#"["zsh","-i","-c","claude --resume 123"]"#,
            )],
        );
        let command = command_for(&pane).unwrap();
        assert!(command.used_restore_argv);
        assert_eq!(
            argv_of(&command),
            vec!["zsh", "-i", "-c", "claude --resume 123"]
        );
        // The recorded base argv must stay the original spawn command.
        assert_eq!(
            restored_spawn_info(&pane, Some(&command)).unwrap().argv,
            ["zsh", "-i"]
        );
    }

    #[test]
    fn obsolete_resume_args_are_ignored() {
        let pane = pane_with_vars(
            &["agent", "--flag"],
            &[(AGENT_RESUME_ARGS, r#"["--resume","123"]"#)],
        );
        let command = command_for(&pane).unwrap();
        assert!(!command.used_restore_argv);
        assert_eq!(argv_of(&command), vec!["agent", "--flag"]);
    }

    #[test]
    fn invalid_restore_argv_falls_back_to_the_base_argv() {
        let pane = pane_with_vars(&["sh"], &[(AGENT_RESTORE_ARGV, "not json")]);
        let command = command_for(&pane).unwrap();
        assert!(!command.used_restore_argv);
        assert_eq!(argv_of(&command), vec!["sh"]);
    }

    #[test]
    fn empty_argv_uses_default_shell() {
        let pane = pane_with_vars(&[], &[]);
        assert!(command_for(&pane).is_none());
    }

    #[test]
    fn agy_foreground_activity_follows_the_process_name() {
        let agy = Some("agy".to_string());
        assert!(agent_foreground_active(agy.as_ref(), Some("agy")));
        assert!(agent_foreground_active(agy.as_ref(), Some("/home/u/.local/bin/agy")));
        assert!(agent_foreground_active(agy.as_ref(), Some("C:\\Tools\\agy.exe")));
        assert!(agent_foreground_active(
            agy.as_ref(),
            Some("/home/u/.local/bin/agy (deleted)")
        ));
        assert!(agent_foreground_active(
            agy.as_ref(),
            Some("/home/u/.local/bin/agy.1796457729107136575.old (deleted)")
        ));
        assert!(agent_foreground_active(
            agy.as_ref(),
            Some("agy.1796457729107136575.old")
        ));
        assert!(agent_foreground_active(
            agy.as_ref(),
            Some("C:\\Users\\u\\.local\\bin\\agy.exe.1796457729107136575.old")
        ));
        assert!(agent_foreground_active(
            agy.as_ref(),
            Some("agy.1796457729107136575.old.exe")
        ));
        assert!(agent_foreground_active(agy.as_ref(), Some("agy.old")));
        assert!(agent_foreground_active(agy.as_ref(), Some("agy.exe.old-20261205")));
        assert!(agent_foreground_active(
            agy.as_ref(),
            Some("/home/u/.local/bin/.agy.old.1a2b3c.tmp (deleted)")
        ));
        assert!(agent_foreground_active(agy.as_ref(), None));
        assert!(!agent_foreground_active(agy.as_ref(), Some("zsh")));
        assert!(!agent_foreground_active(agy.as_ref(), Some("/bin/zsh")));
        assert!(!agent_foreground_active(agy.as_ref(), Some("agy-notify")));
        assert!(!agent_foreground_active(agy.as_ref(), Some("agy.md")));
        assert!(!agent_foreground_active(agy.as_ref(), Some(".agy")));
        assert!(!agent_foreground_active(agy.as_ref(), Some("agy.oldstuff")));

        let claude = Some("claude".to_string());
        // Claude clears its vars from SessionEnd; the process check is agy-only.
        assert!(agent_foreground_active(claude.as_ref(), Some("zsh")));
        assert!(agent_foreground_active(None, Some("zsh")));
    }

    #[test]
    fn empty_cwd_is_ignored() {
        let mut pane = pane_with_vars(&["sh"], &[]);
        pane.cwd = Some(String::new());
        let command = command_for(&pane).unwrap();
        assert!(command.command.get_cwd().is_none());
    }

    #[test]
    fn restore_records_an_empty_base_argv() {
        let pane_state = pane_with_vars(&[], &[(AGENT_RESTORE_ARGV, r#"["agent"]"#)]);
        let command = command_for(&pane_state).unwrap();
        let info = restored_spawn_info(&pane_state, Some(&command)).unwrap();
        assert!(info.argv.is_empty());
        assert_eq!(info.cwd.as_deref(), Some("/tmp"));
        assert!(restored_spawn_info(&pane_with_vars(&["sh"], &[]), None).is_none());
    }

    #[test]
    fn agent_restore_stagger_spaces_only_agent_spawns_within_budget() {
        let t0 = Instant::now();
        let mut stagger =
            AgentRestoreStagger::new(Duration::from_millis(1500), Duration::from_millis(2000));

        // Plain panes and the first agent pane never wait.
        assert_eq!(stagger.next_delay(false, t0), None);
        stagger.record_spawn(false, t0);
        assert_eq!(stagger.next_delay(true, t0), None);
        stagger.record_spawn(true, t0);

        // Plain panes after an agent spawn still do not wait or reset the timer.
        assert_eq!(stagger.next_delay(false, t0), None);
        stagger.record_spawn(false, t0 + Duration::from_millis(200));

        // Second agent pane waits the remaining interval.
        let t1 = t0 + Duration::from_millis(400);
        assert_eq!(
            stagger.next_delay(true, t1),
            Some(Duration::from_millis(1100))
        );
        // Simulate a failed second spawn: `record_spawn` is not called, so once
        // the waited time has elapsed the next agent pane spawns immediately.
        let t2 = t1 + Duration::from_millis(1100);
        assert_eq!(stagger.next_delay(true, t2), None);
        stagger.record_spawn(true, t2);

        // Third agent pane is clamped by the remaining total budget (2000 - 1100 = 900ms).
        assert_eq!(
            stagger.next_delay(true, t2),
            Some(Duration::from_millis(900))
        );
        let t3 = t2 + Duration::from_millis(900);
        stagger.record_spawn(true, t3);

        // Budget exhausted: further agent panes proceed without sleeping.
        assert_eq!(stagger.next_delay(true, t3), None);
    }

    #[test]
    fn codex_foreground_activity_and_model_effort_reseed() {
        let codex = Some("codex".to_string());
        assert!(agent_foreground_active(codex.as_ref(), Some("codex")));
        assert!(agent_foreground_active(codex.as_ref(), Some("codex.exe")));
        assert!(agent_foreground_active(codex.as_ref(), None));
        assert!(!agent_foreground_active(codex.as_ref(), Some("zsh")));
        assert!(!agent_foreground_active(codex.as_ref(), Some("bash")));

        let codex_pane = pane_with_vars(
            &["zsh", "-i"],
            &[
                (AGENT_NAME, "codex"),
                (AGENT_SESSION_ID, "01a2-thread"),
                (AGENT_SHUTDOWN, "1"),
                (AGENT_RESTORE_ARGV, r#"["codex","resume","01a2-thread"]"#),
                (AGENT_MODEL, "gpt-6.3-astra"),
                (AGENT_MODEL_ID, "gpt-6.3-astra"),
                (AGENT_EFFORT, "max"),
                (AGENT_TITLE, "Codex Task"),
                ("agent_state", "waiting:123"),
            ],
        );
        let reseeded = restored_agent_user_vars(&codex_pane, true);
        assert!(reseeded.contains(&(AGENT_MODEL, "gpt-6.3-astra")));
        assert!(reseeded.contains(&(AGENT_EFFORT, "max")));
        assert!(reseeded.contains(&(AGENT_TITLE, "Codex Task")));
        assert!(!reseeded.iter().any(|(k, _)| *k == "agent_state"));
    }

    #[test]
    fn restored_agent_user_vars_reseed_agy_metadata_only() {
        let agy = pane_with_vars(
            &["zsh", "-i"],
            &[
                (AGENT_NAME, "agy"),
                (AGENT_SESSION_ID, "conv-123"),
                (AGENT_SHUTDOWN, "1"),
                (AGENT_RESTORE_ARGV, r#"["agy","--conversation","conv-123"]"#),
                (AGENT_TITLE, "RF对时"),
                (AGENT_RESUME_ARGS, r#"["--old"]"#),
                ("agent_state", "running:1796806850"),
                ("other", "keep-out"),
            ],
        );
        assert_eq!(
            restored_agent_user_vars(&agy, true),
            vec![
                (AGENT_NAME, "agy"),
                (AGENT_SESSION_ID, "conv-123"),
                (AGENT_SHUTDOWN, "1"),
                (AGENT_RESTORE_ARGV, r#"["agy","--conversation","conv-123"]"#),
                (AGENT_TITLE, "RF对时"),
            ]
        );
        // Plain restore (no valid restore_argv) must not re-seed agent vars.
        assert!(restored_agent_user_vars(&agy, false).is_empty());

        // Empty values are omitted.
        let empty_title = pane_with_vars(
            &["zsh", "-i"],
            &[
                (AGENT_NAME, "agy"),
                (AGENT_RESTORE_ARGV, r#"["agy","--conversation","conv-123"]"#),
                (AGENT_TITLE, ""),
            ],
        );
        assert_eq!(
            restored_agent_user_vars(&empty_title, true),
            vec![
                (AGENT_NAME, "agy"),
                (AGENT_RESTORE_ARGV, r#"["agy","--conversation","conv-123"]"#),
            ]
        );

        // Claude Code publishes its own vars from SessionStart and has no
        // foreground-process guard on exit, so restore must not re-seed them.
        let claude = pane_with_vars(
            &["zsh", "-i"],
            &[
                (AGENT_NAME, "claude"),
                (AGENT_SESSION_ID, "sid-1"),
                (AGENT_SHUTDOWN, "1"),
                (
                    AGENT_RESTORE_ARGV,
                    r#"["zsh","-i","-c","claude --resume sid-1"]"#,
                ),
                (AGENT_TITLE, "Claude"),
            ],
        );
        assert!(restored_agent_user_vars(&claude, true).is_empty());

        let unnamed = pane_with_vars(
            &["zsh", "-i"],
            &[(AGENT_RESTORE_ARGV, r#"["agent"]"#), (AGENT_SHUTDOWN, "1")],
        );
        assert!(restored_agent_user_vars(&unnamed, true).is_empty());
    }

    #[test]
    fn session_state_round_trips() {
        let state = SessionState {
            version: SESSION_VERSION,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            active_workspace: Some("work".to_string()),
            windows: vec![WindowState {
                workspace: "default".to_string(),
                active_tab: 0,
                tabs: vec![TabState {
                    title: "tab".to_string(),
                    pane: None,
                    panes: vec![PaneState {
                        cwd: Some("/tmp".to_string()),
                        argv: vec!["sh".to_string()],
                        env: BTreeMap::new(),
                        title: "sh".to_string(),
                        domain: Some(HOST_DOMAIN.to_string()),
                        skip_domain_fixup: false,
                        user_vars: BTreeMap::new(),
                    }],
                    layout: None,
                    active_pane: 0,
                    zoomed: false,
                    zone: TabZone::Normal,
                    pin_id: None,
                    group_id: None,
                    meta: BTreeMap::new(),
                }],
                groups: Vec::new(),
            }],
        };
        let encoded = serde_json::to_string(&state).unwrap();
        // Version 2 writes `panes`, not the version 1 `pane` key.
        assert!(encoded.contains("\"panes\""));
        assert!(!encoded.contains("\"pane\""));
        let decoded: SessionState = serde_json::from_str(&encoded).unwrap();
        assert_eq!(state, decoded);
    }

    #[test]
    fn layout_uses_the_documented_json_shape() {
        let layout = LayoutNode::Split {
            direction: SplitDirection::Vertical,
            first_size: TerminalSize {
                cols: 60,
                rows: 40,
                pixel_width: 0,
                pixel_height: 0,
                dpi: 0,
            },
            second_size: TerminalSize {
                cols: 60,
                rows: 10,
                pixel_width: 0,
                pixel_height: 0,
                dpi: 0,
            },
            first: Box::new(LayoutNode::Leaf(0)),
            second: Box::new(LayoutNode::Leaf(1)),
        };
        let value = serde_json::to_value(&layout).unwrap();
        assert_eq!(value["Split"]["direction"], "Vertical");
        assert_eq!(value["Split"]["first"], serde_json::json!({"Leaf": 0}));
        assert_eq!(value["Split"]["second"], serde_json::json!({"Leaf": 1}));
        assert_eq!(value["Split"]["first_size"]["cols"], 60);
    }

    #[test]
    fn version_1_snapshot_normalizes_to_a_single_pane_tab() {
        let dir = std::env::temp_dir().join(format!("wezterm-session-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v1.json");
        std::fs::write(
            &path,
            r#"{
                "version": 1,
                "created_at": "2026-01-01T00:00:00Z",
                "windows": [{
                    "workspace": "default",
                    "active_tab": 0,
                    "tabs": [{
                        "title": "old",
                        "active_tab": 0,
                        "pane": {"cwd": "/tmp", "argv": ["sh"], "title": "sh"}
                    }]
                }]
            }"#,
        )
        .unwrap();
        let state = read_json(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let tab = &state.windows[0].tabs[0];
        assert_eq!(tab.panes.len(), 1);
        assert_eq!(tab.panes[0].argv, vec!["sh".to_string()]);
        assert!(tab.pane.is_none());
        assert!(tab.layout.is_none());
        assert_eq!(tab.active_pane, 0);
        assert!(!tab.zoomed);
    }

    fn leaf(index: usize) -> LayoutNode {
        LayoutNode::Leaf(index)
    }

    fn split(first: LayoutNode, second: LayoutNode) -> LayoutNode {
        LayoutNode::Split {
            direction: SplitDirection::Horizontal,
            first_size: TerminalSize {
                cols: 10,
                rows: 5,
                pixel_width: 0,
                pixel_height: 0,
                dpi: 0,
            },
            second_size: TerminalSize {
                cols: 20,
                rows: 5,
                pixel_width: 0,
                pixel_height: 0,
                dpi: 0,
            },
            first: Box::new(first),
            second: Box::new(second),
        }
    }

    #[test]
    fn pruning_collapses_a_split_with_one_remaining_side() {
        let tree = split(leaf(0), split(leaf(1), leaf(2)));
        let pruned = prune_layout(&tree, &|index| index != 1).unwrap();
        // Leaf 1's split collapses to leaf 2, which takes its place.
        match pruned {
            LayoutNode::Split { second, .. } => {
                assert_eq!(*second, leaf(2));
            }
            other => panic!("expected a split, got {:?}", other),
        }
        assert_eq!(prune_layout(&tree, &|_| false), None);
        assert_eq!(
            prune_layout(&tree, &|_| true).unwrap(),
            tree,
            "nothing pruned keeps the tree"
        );
    }

    #[test]
    fn compacting_renumbers_leaves_in_preorder() {
        let tree = split(split(leaf(0), leaf(2)), leaf(3));
        let slots = vec![
            Some(pane_with_vars(&["a"], &[])),
            None,
            Some(pane_with_vars(&["b"], &[])),
            Some(pane_with_vars(&["c"], &[])),
        ];
        let pruned = prune_layout(&tree, &|index| {
            slots.get(index).is_some_and(|s| s.is_some())
        })
        .unwrap();
        let mut mapping = HashMap::new();
        let mut panes = Vec::new();
        let compacted = compact_layout(&pruned, &slots, &mut mapping, &mut panes);
        assert_eq!(panes.len(), 3);
        assert_eq!(mapping.get(&0), Some(&0));
        assert_eq!(mapping.get(&2), Some(&1));
        assert_eq!(mapping.get(&3), Some(&2));
        match compacted {
            LayoutNode::Split { first, second, .. } => {
                assert_eq!(*second, leaf(2));
                match *first {
                    LayoutNode::Split { first, second, .. } => {
                        assert_eq!(*first, leaf(0));
                        assert_eq!(*second, leaf(1));
                    }
                    other => panic!("expected a nested split, got {:?}", other),
                }
            }
            other => panic!("expected a split, got {:?}", other),
        }
        assert_eq!(panes[0].argv, vec!["a".to_string()]);
        assert_eq!(panes[1].argv, vec!["b".to_string()]);
    }

    #[test]
    fn split_sizes_preserve_proportions_and_leave_room_for_both_panes() {
        // Same node size: exact cell count.
        assert_eq!(split_size_for(31, 10, 20), Some(SplitSize::Cells(20)));
        // A shrunken node keeps the proportion.
        assert_eq!(split_size_for(15, 10, 20), Some(SplitSize::Cells(9)));
        // Too small on either side: collapse instead of a zero-size pane.
        assert_eq!(split_size_for(2, 10, 20), None);
        assert_eq!(split_size_for(10, 0, 9), None);
        // A 3-cell node keeps one cell on each side.
        assert_eq!(split_size_for(3, 10, 20), Some(SplitSize::Cells(1)));
        assert_eq!(split_size_for(80, 1, 148), Some(SplitSize::Cells(78)));
    }
}

fn path_string(url: &url::Url) -> Option<String> {
    if url.scheme() != "file" {
        return None;
    }
    url.to_file_path()
        .ok()
        .map(|path| path.to_string_lossy().into_owned())
        .or_else(|| {
            percent_encoding::percent_decode_str(url.path())
                .decode_utf8()
                .ok()
                .filter(|path| !path.is_empty())
                .map(|path| path.into_owned())
        })
}

pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, state: &T, label: &str) -> Result<()> {
    let data = serde_json::to_vec_pretty(state).with_context(|| format!("serializing {label}"))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    config::create_user_owned_dirs(parent)
        .with_context(|| format!("creating {}", parent.display()))?;

    // Stage on the destination filesystem so both replacements are atomic.
    // NamedTempFile uses exclusive creation and private permissions (0600 on
    // Unix); snapshots can contain credentials in argv, env and user vars.
    let mut temp = tempfile::NamedTempFile::new_in(parent).with_context(|| {
        format!(
            "creating a {label} temporary file in {}",
            parent.display()
        )
    })?;
    temp.write_all(&data)
        .with_context(|| format!("writing the {label} temporary file"))?;
    temp.as_file()
        .sync_all()
        .with_context(|| format!("syncing {label}"))?;

    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.file_type().is_file(),
                "{label} destination {} is not a regular file",
                path.display()
            );
            let mut options = std::fs::OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW);
            }
            let mut previous = options
                .open(path)
                .with_context(|| format!("opening prior {label} {}", path.display()))?;
            let mut backup_path = path.as_os_str().to_os_string();
            backup_path.push(".bak");
            let backup_path = PathBuf::from(backup_path);
            let mut backup = tempfile::NamedTempFile::new_in(parent)
                .with_context(|| format!("creating the {label} backup temporary file"))?;
            std::io::copy(&mut previous, &mut backup)
                .with_context(|| format!("backing up {}", path.display()))?;
            backup
                .as_file()
                .sync_all()
                .with_context(|| format!("syncing {label} backup"))?;
            // Never follow an existing backup symlink or truncate the previous
            // backup in place. If backup creation fails, keep the live snapshot.
            backup
                .persist(&backup_path)
                .map_err(|err| err.error)
                .with_context(|| format!("replacing {label} backup {}", backup_path.display()))?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err).with_context(|| format!("checking {}", path.display())),
    }
    temp.persist(path)
        .map_err(|err| err.error)
        .with_context(|| format!("replacing {label} {}", path.display()))?;
    Ok(())
}

fn write_json(path: &Path, state: &SessionState) -> Result<()> {
    write_json_atomic(path, state, "workspace")
}

#[cfg(test)]
mod snapshot_write_tests {
    use super::*;

    fn snapshot(label: &str) -> SessionState {
        let mut state = SessionState::new();
        state.created_at = label.to_string();
        state
    }

    fn assert_snapshot(path: &Path, expected: &SessionState) {
        let bytes = std::fs::read(path).unwrap();
        let actual: SessionState = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(&actual, expected);
    }

    #[test]
    fn writes_and_replaces_complete_snapshot_and_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");
        let backup = dir.path().join("workspace.json.bak");
        let first = snapshot("first");
        let second = snapshot("second");
        let third = snapshot("third");
        write_json(&path, &first).unwrap();
        assert!(!backup.exists());
        write_json(&path, &second).unwrap();
        assert_snapshot(&path, &second);
        assert_snapshot(&backup, &first);
        write_json(&path, &third).unwrap();
        assert_snapshot(&path, &third);
        assert_snapshot(&backup, &second);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn failed_backup_keeps_prior_snapshot_and_cleans_temporary_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");
        let backup = dir.path().join("workspace.json.bak");
        let first = snapshot("first");
        write_json(&path, &first).unwrap();
        // A directory cannot be atomically replaced with the backup file.
        std::fs::create_dir(&backup).unwrap();
        assert!(write_json(&path, &snapshot("second")).is_err());
        assert_snapshot(&path, &first);
        assert!(backup.is_dir());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_and_backup_are_private_even_when_replacing_a_public_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");
        let backup = dir.path().join("workspace.json.bak");
        write_json(&path, &snapshot("first")).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_json(&path, &snapshot("second")).unwrap();
        for file in [&path, &backup] {
            assert_eq!(
                std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn existing_backup_and_legacy_temporary_symlinks_cannot_overwrite_other_files() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");
        let backup = dir.path().join("workspace.json.bak");
        let legacy_temp = dir
            .path()
            .join(format!("workspace.json.tmp-{}", std::process::id()));
        let victim = dir.path().join("unrelated");
        std::fs::write(&victim, "keep me").unwrap();
        let first = snapshot("first");
        write_json(&path, &first).unwrap();
        symlink(&victim, &backup).unwrap();
        symlink(&victim, &legacy_temp).unwrap();
        write_json(&path, &snapshot("second")).unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me");
        assert_snapshot(&backup, &first);
        assert!(!std::fs::symlink_metadata(&backup)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(std::fs::symlink_metadata(&legacy_temp)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_workspace_symlinks_including_dangling_ones() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");
        let target = dir.path().join("unrelated");
        symlink(&target, &path).unwrap();
        assert!(write_json(&path, &snapshot("first")).is_err());
        assert!(!target.exists());
        std::fs::write(&target, "keep me").unwrap();
        assert!(write_json(&path, &snapshot("second")).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep me");
        assert!(std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn backup_preserves_non_utf8_path_bytes() {
        use std::os::unix::ffi::OsStringExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(std::ffi::OsString::from_vec(
            b"workspace-\xff.json".to_vec(),
        ));
        let backup = dir.path().join(std::ffi::OsString::from_vec(
            b"workspace-\xff.json.bak".to_vec(),
        ));
        let first = snapshot("first");
        write_json(&path, &first).unwrap();
        write_json(&path, &snapshot("second")).unwrap();
        assert_snapshot(&backup, &first);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}

fn normalize_state(state: &mut SessionState) {
    for window in &mut state.windows {
        for tab in &mut window.tabs {
            if tab.panes.is_empty() {
                // Version 1: exactly one pane in `pane`.
                if let Some(pane) = tab.pane.take() {
                    tab.panes.push(pane);
                }
                tab.layout = None;
                tab.active_pane = 0;
                tab.zoomed = false;
            }
            if state.version < SESSION_VERSION {
                for pane in &mut tab.panes {
                    pane.domain = Some(HOST_DOMAIN.to_string());
                    pane.skip_domain_fixup = !pane.argv.is_empty();
                }
            }
        }
    }
}

fn read_json(path: &Path) -> Result<SessionState> {
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mut state: SessionState = serde_json::from_slice(&data)
        .with_context(|| format!("parsing workspace {}", path.display()))?;
    if !(1..=SESSION_VERSION).contains(&state.version) {
        return Err(anyhow!(
            "unsupported workspace version {} in {}",
            state.version,
            path.display()
        ));
    }
    normalize_state(&mut state);
    Ok(state)
}

fn truthy(value: Option<&String>) -> bool {
    matches!(value.map(|v| v.as_str()), Some("1" | "true" | "yes"))
}

/// agy has no SessionEnd lifecycle hook, so its pane keeps `agent.shutdown`
/// and `agent.restore_argv` after the conversation ends. The pane's foreground
/// process is the exit signal: once agy is gone the pane is a plain shell (or
/// dead, which the caller already handles).
///
/// Self-update renames the running executable to `<exe>.<unix_nano>.old` (and
/// unlinks it on Unix, so Linux `/proc/<pid>/exe` reports `agy.<ts>.old (deleted)`
/// and Windows reports `agy.exe.<ts>.old`). Match those renamed executables as
/// well so live sessions are not treated as exited during save/shutdown.
fn strip_self_update_old_suffix(name: &str) -> Option<&str> {
    let mut end = name.len();
    while let Some(pos) = name[..end].rfind(".old") {
        let tail = &name[pos + 4..];
        let valid_tail = tail.is_empty()
            || (matches!(tail.as_bytes()[0], b'-' | b'.' | b'_')
                && tail
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')));
        if valid_tail {
            let prefix = &name[..pos];
            if let Some(dot) = prefix.rfind('.') {
                let token = &prefix[dot + 1..];
                if !token.is_empty() && token.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Some(&prefix[..dot]);
                }
            }
            return Some(prefix);
        }
        if pos == 0 {
            break;
        }
        end = pos;
    }
    None
}

fn is_named_agent_executable(expected: &str, name: &str) -> bool {
    let base = name.rsplit(|c| c == '/' || c == '\\').next().unwrap_or(name);
    let mut normalized = base.to_ascii_lowercase();
    if let Some(prefix) = normalized.strip_suffix("(deleted)") {
        let trimmed = prefix.trim_end();
        if trimmed.len() < prefix.len() {
            normalized = trimmed.to_string();
        }
    }
    if let Some(prefix) = normalized.strip_suffix(".exe") {
        normalized = prefix.to_string();
    }
    if let Some(before_old) = strip_self_update_old_suffix(&normalized) {
        let mut stem = before_old.strip_prefix('.').unwrap_or(before_old);
        if let Some(no_exe) = stem.strip_suffix(".exe") {
            stem = no_exe;
        }
        return stem == expected;
    }
    normalized == expected
}

fn is_agy_executable(name: &str) -> bool {
    is_named_agent_executable("agy", name)
}

fn is_codex_executable(name: &str) -> bool {
    is_named_agent_executable("codex", name)
}

/// Unknown foreground information keeps the old behaviour (target the pane),
/// so a platform that cannot report the process never drops a live session.
fn agent_foreground_active(name: Option<&String>, foreground: Option<&str>) -> bool {
    match name.map(String::as_str) {
        Some("agy") => foreground.is_none_or(is_agy_executable),
        Some("codex") => foreground.is_none_or(is_codex_executable),
        _ => true,
    }
}

fn shutdown_identity(pane: &Arc<dyn Pane>) -> Option<(Option<String>, Option<String>)> {
    if pane.is_dead() {
        return None;
    }
    let mut vars = pane.copy_user_vars();
    if !truthy(vars.get(AGENT_SHUTDOWN)) {
        return None;
    }
    if matches!(vars.get(AGENT_NAME).map(String::as_str), Some("agy" | "codex")) {
        let foreground = pane.get_foreground_process_name(CachePolicy::FetchImmediate);
        if !agent_foreground_active(vars.get(AGENT_NAME), foreground.as_deref()) {
            return None;
        }
    }
    let session = vars.remove(AGENT_SESSION_ID);
    let command = if session.is_none() {
        vars.remove(AGENT_RESTORE_ARGV)
    } else {
        None
    };
    Some((session, command))
}

fn restore_argv(user_vars: &BTreeMap<String, String>) -> Option<Vec<String>> {
    let raw = user_vars.get(AGENT_RESTORE_ARGV)?;
    match serde_json::from_str::<Vec<String>>(raw) {
        Ok(argv) if !argv.is_empty() && !argv[0].is_empty() => Some(argv),
        Ok(_) => {
            log::warn!("restore workspace: ignoring empty {AGENT_RESTORE_ARGV}");
            None
        }
        Err(err) => {
            log::warn!("restore workspace: ignoring invalid {AGENT_RESTORE_ARGV}: {err:#}");
            None
        }
    }
}

struct RestoreCommand {
    command: portable_pty::CommandBuilder,
    used_restore_argv: bool,
}

fn user_bin_candidates(home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = home {
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join(".cargo").join("bin"));
    }
    #[cfg(unix)]
    {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
    }
    dirs
}

fn augment_restore_path(
    current_path: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
) -> Option<std::ffi::OsString> {
    let existing: Vec<PathBuf> = current_path
        .map(|p| std::env::split_paths(p).collect())
        .unwrap_or_default();
    let mut additions: Vec<PathBuf> = Vec::new();
    for dir in user_bin_candidates(home) {
        if dir.is_dir() && !existing.iter().any(|p| p == &dir) && !additions.iter().any(|p| p == &dir)
        {
            additions.push(dir);
        }
    }
    if additions.is_empty() {
        return current_path.map(|p| p.to_os_string());
    }
    additions.extend(existing);
    std::env::join_paths(additions).ok()
}

fn command_for(pane: &PaneState) -> Option<RestoreCommand> {
    if pane.user_vars.contains_key(AGENT_RESUME_ARGS) {
        // Both vars are present on snapshots written during the transition:
        // restore_argv wins, so the obsolete one is just debug noise. Warn
        // only when it is the only metadata, because then the session cannot
        // resume.
        if pane.user_vars.contains_key(AGENT_RESTORE_ARGV) {
            log::debug!(
                "restore workspace: ignoring obsolete {AGENT_RESUME_ARGS}: argv={:?}",
                pane.argv
            );
        } else {
            log::warn!(
                "restore workspace: ignoring obsolete {AGENT_RESUME_ARGS} (use {AGENT_RESTORE_ARGV}): argv={:?}",
                pane.argv
            );
        }
    }
    let replacement = restore_argv(&pane.user_vars);
    let used_restore_argv = replacement.is_some();
    let argv = replacement.unwrap_or_else(|| pane.argv.clone());
    let is_host_domain = pane.domain.as_deref().unwrap_or(HOST_DOMAIN) == HOST_DOMAIN;
    let enriched_path = if used_restore_argv && is_host_domain {
        let base_path = pane
            .env
            .get("PATH")
            .map(std::ffi::OsString::from)
            .or_else(|| std::env::var_os("PATH"));
        augment_restore_path(base_path.as_deref(), Some(config::HOME_DIR.as_path()))
    } else {
        None
    };
    let mut command = match argv.split_first() {
        Some((program, args)) => {
            let mut command = portable_pty::CommandBuilder::new(program);
            command.args(args);
            command
        }
        None if !pane.env.is_empty() => portable_pty::CommandBuilder::new_default_prog(),
        None => return None,
    };
    if let Some(cwd) = resolve_restore_cwd(pane) {
        command.cwd(cwd);
    }
    for (key, value) in &pane.env {
        command.env(key, value);
    }
    if let Some(path) = enriched_path {
        command.env("PATH", path);
    }
    Some(RestoreCommand {
        command,
        used_restore_argv,
    })
}

/// Build the fallback base-shell command (ignoring `agent.restore_argv`) used
/// when an agent command fails to spawn so the tab/split is never lost.
fn base_shell_command_for(pane: &PaneState) -> Option<portable_pty::CommandBuilder> {
    let mut command = match pane.argv.split_first() {
        Some((program, args)) => {
            let mut command = portable_pty::CommandBuilder::new(program);
            command.args(args);
            command
        }
        None if !pane.env.is_empty() => portable_pty::CommandBuilder::new_default_prog(),
        None => return None,
    };
    if let Some(cwd) = resolve_restore_cwd(pane) {
        command.cwd(cwd);
    }
    for (key, value) in &pane.env {
        command.env(key, value);
    }
    Some(command)
}

/// Spawn info to record after restoring a pane.  When the pane was started
/// from `agent.restore_argv`, the original spawn argv is recorded even when it
/// is empty (the default-shell case): recording the replacement command would
/// make the next save restore the old agent session again.
fn restored_spawn_info(pane: &PaneState, command: Option<&RestoreCommand>) -> Option<SpawnInfo> {
    command
        .filter(|cmd| cmd.used_restore_argv)
        .map(|_| SpawnInfo {
            argv: pane.argv.clone(),
            cwd: pane.cwd.clone(),
            env: pane.env.clone(),
            domain: pane.domain.as_deref().unwrap_or(HOST_DOMAIN).to_string(),
            skip_domain_fixup: pane.skip_domain_fixup,
        })
}

fn spawn_domain(pane: &PaneState) -> SpawnTabDomain {
    SpawnTabDomain::DomainName(pane.domain.as_deref().unwrap_or(HOST_DOMAIN).to_string())
}

fn skip_domain_fixup(pane: &PaneState, command: Option<&RestoreCommand>) -> bool {
    pane.skip_domain_fixup && command.is_some_and(|cmd| !cmd.used_restore_argv)
}

/// Space out consecutive `agent.restore_argv` spawns without delaying plain
/// shell panes or letting a very large workspace exceed the client read timeout.
pub(crate) struct AgentRestoreStagger {
    interval: Duration,
    max_total: Duration,
    total_slept: Duration,
    last_spawn: Option<Instant>,
}

impl AgentRestoreStagger {
    pub(crate) fn new(interval: Duration, max_total: Duration) -> Self {
        Self {
            interval,
            max_total,
            total_slept: Duration::ZERO,
            last_spawn: None,
        }
    }

    pub(crate) fn next_delay(&mut self, used_restore_argv: bool, now: Instant) -> Option<Duration> {
        if !used_restore_argv {
            return None;
        }
        let last = self.last_spawn?;
        let remaining_budget = self.max_total.saturating_sub(self.total_slept);
        if remaining_budget.is_zero() {
            return None;
        }
        let elapsed = now.saturating_duration_since(last);
        let wait = self.interval.saturating_sub(elapsed).min(remaining_budget);
        if wait.is_zero() {
            return None;
        }
        self.total_slept = self.total_slept.saturating_add(wait);
        Some(wait)
    }

    pub(crate) fn record_spawn(&mut self, used_restore_argv: bool, now: Instant) {
        if used_restore_argv {
            self.last_spawn = Some(now);
        }
    }
}

/// Re-seed saved `agent.*` metadata for `agy` and `codex` on restore so tab
/// titles, tooltips (model/effort), graceful shutdown markers, and subsequent
/// snapshots work immediately before the first turn. Re-seeding is safe for
/// both because `save-workspace` and `close-agent-sessions` verify the pane's
/// foreground process is still active. Claude Code fires `SessionStart` on
/// launch and drops to an interactive shell on failure, so its vars stay
/// unpublished until its own hook runs.
fn restored_agent_user_vars<'a>(
    pane: &'a PaneState,
    used_restore_argv: bool,
) -> Vec<(&'static str, &'a str)> {
    if !used_restore_argv {
        return Vec::new();
    }
    if !matches!(
        pane.user_vars.get(AGENT_NAME).map(String::as_str),
        Some("agy" | "codex")
    ) {
        return Vec::new();
    }
    // Publish `agent.session_id` before `agent.title` so Lua's
    // `user-var-changed` handler already sees the session id when updating
    // the window/tab title. Never re-seed transient `agent_state` or
    // obsolete `agent.resume_args`.
    [
        AGENT_NAME,
        AGENT_SESSION_ID,
        AGENT_SHUTDOWN,
        AGENT_RESTORE_ARGV,
        AGENT_MODEL,
        AGENT_MODEL_ID,
        AGENT_EFFORT,
        AGENT_TITLE,
    ]
    .iter()
    .copied()
    .filter_map(|key| {
        pane.user_vars
            .get(key)
            .filter(|value| !value.is_empty())
            .map(|value| (key, value.as_str()))
    })
    .collect()
}

fn apply_restored_agent_user_vars(
    mux: &Mux,
    pane: &Arc<dyn Pane>,
    saved: &PaneState,
    used_restore_argv: bool,
) {
    let pane_id = pane.pane_id();
    for (name, value) in restored_agent_user_vars(saved, used_restore_argv) {
        pane.set_user_var(name, Some(value));
        mux.notify(crate::MuxNotification::Alert {
            pane_id,
            alert: wezterm_term::Alert::SetUserVar {
                name: name.to_string(),
                value: value.to_string(),
            },
        });
    }
}

fn filter_whitelisted_agent_argv(
    program: &str,
    argv: &[String],
    bool_flags: &[&str],
    value_flags: &[&str],
    session_flag: Option<&str>,
    allow_resume_subcmd: bool,
) -> (Vec<String>, Option<String>) {
    let mut out = vec![program.to_string()];
    let mut session_id: Option<String> = None;
    let mut i = 1usize;
    while i < argv.len() {
        let arg = &argv[i];
        if allow_resume_subcmd && arg == "resume" {
            if let Some(next) = argv.get(i + 1).filter(|v| !v.is_empty() && !v.starts_with('-')) {
                out.push("resume".to_string());
                out.push(next.clone());
                session_id = Some(next.clone());
                i += 2;
                continue;
            }
        }
        if bool_flags.iter().any(|f| f == arg) {
            out.push(arg.clone());
            i += 1;
            continue;
        }
        if let Some(flag) = value_flags.iter().find(|&&f| f == arg) {
            if let Some(val) = argv.get(i + 1) {
                out.push((*flag).to_string());
                out.push(val.clone());
                if session_flag == Some(*flag) && !val.is_empty() {
                    session_id = Some(val.clone());
                }
                i += 2;
                continue;
            }
        }
        if let Some((flag, val)) = arg.split_once('=') {
            if value_flags.iter().any(|&f| f == flag) {
                out.push(arg.clone());
                if session_flag == Some(flag) && !val.is_empty() {
                    session_id = Some(val.to_string());
                }
                i += 1;
                continue;
            }
        }
        i += 1;
    }
    (out, session_id)
}

/// Fallback when a pane is running `agy`, `codex`, or `claude` in the
/// foreground but `agent.restore_argv` has not been published via hooks yet
/// (e.g., before the first prompt or when a hook timed out).
fn synthesize_foreground_agent_vars(
    info: &procinfo::LocalProcessInfo,
) -> Option<BTreeMap<String, String>> {
    let exe_str = info.executable.to_string_lossy();
    let probe = if exe_str.is_empty() {
        info.name.as_str()
    } else {
        exe_str.as_ref()
    };
    let (agent_name, restore_list, session_id) = if is_agy_executable(probe)
        || is_agy_executable(&info.name)
    {
        let (list, sid) = filter_whitelisted_agent_argv(
            "agy",
            &info.argv,
            &["--dangerously-skip-permissions"],
            &[
                "--model",
                "--effort",
                "--mode",
                "--agent",
                "--add-dir",
                "--project",
                "--settings",
                "--conversation",
            ],
            Some("--conversation"),
            false,
        );
        ("agy", list, sid)
    } else if is_codex_executable(probe) || is_codex_executable(&info.name) {
        let (list, sid) = filter_whitelisted_agent_argv(
            "codex",
            &info.argv,
            &["--dangerously-bypass-approvals-and-sandbox", "--full-auto"],
            &[
                "-p",
                "--profile",
                "-m",
                "--model",
                "-c",
                "--config",
                "-a",
                "--ask-for-approval",
                "-s",
                "--sandbox",
            ],
            None,
            true,
        );
        ("codex", list, sid)
    } else if is_named_agent_executable("claude", probe)
        || is_named_agent_executable("claude", &info.name)
    {
        let (list, sid) = filter_whitelisted_agent_argv(
            "claude",
            &info.argv,
            &["--dangerously-skip-permissions"],
            &[
                "--permission-mode",
                "--model",
                "--effort",
                "--settings",
                "--add-dir",
                "--resume",
            ],
            Some("--resume"),
            false,
        );
        ("claude", list, sid)
    } else {
        return None;
    };

    let restore_json = serde_json::to_string(&restore_list).ok()?;
    let mut vars = BTreeMap::new();
    vars.insert(AGENT_NAME.to_string(), agent_name.to_string());
    vars.insert(AGENT_SHUTDOWN.to_string(), "1".to_string());
    vars.insert(AGENT_RESTORE_ARGV.to_string(), restore_json);
    if let Some(sid) = session_id {
        vars.insert(AGENT_SESSION_ID.to_string(), sid);
    }
    Some(vars)
}

/// Serializable state for one pane, or `None` when the pane has no local
/// spawn command (ssh/tmux); such panes are pruned instead of being silently
/// replaced by the default shell.
fn pane_state(pane: &Arc<dyn Pane>) -> Option<PaneState> {
    let spawn = pane.get_spawn_info()?;
    // A named domain can map its working directory just like its argv.
    // An OSC 7 path comes from inside the domain; a host process path may
    // already have been transformed and should not be passed through again.
    let cwd = if spawn.domain == HOST_DOMAIN {
        pane.get_current_working_dir(CachePolicy::AllowStale)
    } else {
        pane.downcast_ref::<LocalPane>()
            .and_then(LocalPane::reported_working_dir)
    }
    .as_ref()
    .and_then(path_string)
    .or_else(|| spawn.cwd.clone());
    let mut user_vars = pane
        .copy_user_vars()
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    // Do not let a stale agy record resume a conversation after the user has
    // exited it: the pane is now a shell (or another program) even though its
    // last agent vars were never cleared.
    let fg_policy = if pane.is_dead() {
        CachePolicy::AllowStale
    } else {
        CachePolicy::FetchImmediate
    };
    if !agent_foreground_active(
        user_vars.get(AGENT_NAME),
        pane.get_foreground_process_name(fg_policy).as_deref(),
    ) {
        for key in [
            AGENT_NAME,
            AGENT_SESSION_ID,
            AGENT_SHUTDOWN,
            AGENT_RESTORE_ARGV,
            AGENT_RESUME_ARGS,
            AGENT_MODEL,
            AGENT_MODEL_ID,
            AGENT_EFFORT,
            AGENT_TITLE,
        ] {
            user_vars.remove(key);
        }
    }
    if !pane.is_dead() && !user_vars.contains_key(AGENT_RESTORE_ARGV) {
        if let Some(fg_info) = pane.get_foreground_process_info(CachePolicy::FetchImmediate) {
            if let Some(synth) = synthesize_foreground_agent_vars(&fg_info) {
                for (k, v) in synth {
                    user_vars.entry(k).or_insert(v);
                }
            }
        }
    }
    Some(PaneState {
        cwd,
        argv: spawn.argv.clone(),
        env: spawn.env.clone(),
        title: pane.get_title(),
        domain: Some(spawn.domain),
        skip_domain_fixup: spawn.skip_domain_fixup,
        user_vars,
    })
}

/// Convert a tab's pane tree into a serializable layout.  Leaf indices are the
/// tab's topological pane indices (the same ones `iter_panes_ignoring_zoom`
/// reports), so active/zoom indices line up before pruning.
fn layout_to_state(
    node: &TabLayoutNode,
    index_of: &HashMap<PaneId, usize>,
    panes: &mut Vec<Option<PaneState>>,
    skipped: &mut usize,
) -> LayoutNode {
    match node {
        TabLayoutNode::Leaf { pane } => {
            let index = *index_of
                .get(&pane.pane_id())
                .expect("a layout pane belongs to its tab");
            let state = pane_state(pane);
            if state.is_none() {
                *skipped += 1;
                log::warn!(
                    "save workspace: skipping pane {}; it has no local spawn command",
                    pane.pane_id()
                );
            }
            if panes.len() <= index {
                panes.resize(index + 1, None);
            }
            panes[index] = state;
            LayoutNode::Leaf(index)
        }
        TabLayoutNode::Split {
            direction,
            first_size,
            second_size,
            first_node,
            second_node,
        } => {
            let first = layout_to_state(first_node, index_of, panes, skipped);
            let second = layout_to_state(second_node, index_of, panes, skipped);
            LayoutNode::Split {
                direction: *direction,
                first_size: *first_size,
                second_size: *second_size,
                first: Box::new(first),
                second: Box::new(second),
            }
        }
    }
}

/// Drop leaves whose panes cannot be restored.  A split with one remaining
/// side collapses to that side (which then fills the whole node area); a split
/// with none is dropped.  This keeps every leaf in the saved file local.
fn prune_layout<F>(node: &LayoutNode, keep: &F) -> Option<LayoutNode>
where
    F: Fn(usize) -> bool,
{
    match node {
        LayoutNode::Leaf(index) => keep(*index).then_some(LayoutNode::Leaf(*index)),
        LayoutNode::Split {
            direction,
            first_size,
            second_size,
            first,
            second,
        } => match (prune_layout(first, keep), prune_layout(second, keep)) {
            (Some(first), Some(second)) => Some(LayoutNode::Split {
                direction: *direction,
                first_size: *first_size,
                second_size: *second_size,
                first: Box::new(first),
                second: Box::new(second),
            }),
            (Some(node), None) | (None, Some(node)) => Some(node),
            (None, None) => None,
        },
    }
}

/// Renumber surviving leaves to compact preorder indices and copy their pane
/// states into `panes`.  `mapping` maps the old topological index to the new
/// one for active/zoom lookup.
fn compact_layout(
    node: &LayoutNode,
    slots: &[Option<PaneState>],
    mapping: &mut HashMap<usize, usize>,
    panes: &mut Vec<PaneState>,
) -> LayoutNode {
    match node {
        LayoutNode::Leaf(index) => {
            let state = slots
                .get(*index)
                .and_then(|slot| slot.clone())
                .expect("a pruned leaf keeps its pane state");
            let new_index = panes.len();
            mapping.insert(*index, new_index);
            panes.push(state);
            LayoutNode::Leaf(new_index)
        }
        LayoutNode::Split {
            direction,
            first_size,
            second_size,
            first,
            second,
        } => LayoutNode::Split {
            direction: *direction,
            first_size: *first_size,
            second_size: *second_size,
            first: Box::new(compact_layout(first, slots, mapping, panes)),
            second: Box::new(compact_layout(second, slots, mapping, panes)),
        },
    }
}

fn first_leaf(node: &LayoutNode) -> usize {
    match node {
        LayoutNode::Leaf(index) => *index,
        LayoutNode::Split { first, .. } => first_leaf(first),
    }
}

fn layout_minimum(node: &LayoutNode, axis: SplitDirection) -> usize {
    match node {
        LayoutNode::Leaf(_) => 1,
        LayoutNode::Split {
            direction,
            first,
            second,
            ..
        } => {
            let first = layout_minimum(first, axis);
            let second = layout_minimum(second, axis);
            if *direction == axis {
                first.saturating_add(second).saturating_add(1)
            } else {
                first.max(second)
            }
        }
    }
}

/// Scale the saved second pane into the available cells and leave a separator
/// and at least one cell for the first pane. A cell request avoids the rounding
/// of the percent-based splitter for narrow or heavily asymmetric splits.
fn split_size_for(axis_total: usize, first: usize, second: usize) -> Option<SplitSize> {
    if axis_total < 3 || first == 0 || second == 0 {
        return None;
    }
    let saved_pane_total = first as u128 + second as u128;
    let available = (axis_total - 1) as u128;
    let second = (second as u128 * available + saved_pane_total / 2) / saved_pane_total;
    Some(SplitSize::Cells((second as usize).clamp(1, axis_total - 2)))
}

/// Rebuild splits top-down. If the second branch cannot be placed, the
/// first branch can still subdivide the entire area occupied by the anchor.
fn build_layout_node<'a>(
    mux: &'a Mux,
    panes: &'a [PaneState],
    node: &'a LayoutNode,
    anchor: Arc<dyn Pane>,
    leaf_pane_ids: &'a mut [Option<PaneId>],
    errors: &'a mut Vec<String>,
    stagger: &'a mut AgentRestoreStagger,
) -> Pin<Box<dyn std::future::Future<Output = ()> + 'a>> {
    Box::pin(async move {
        let LayoutNode::Split {
            direction,
            first_size,
            second_size,
            first,
            second,
        } = node
        else {
            return;
        };
        let dims = anchor.get_dimensions();
        let (axis_total, first_axis, second_axis) = match direction {
            SplitDirection::Horizontal => (dims.cols, first_size.cols, second_size.cols),
            SplitDirection::Vertical => (dims.viewport_rows, first_size.rows, second_size.rows),
        };
        let second_leaf = first_leaf(second);
        let size = split_size_for(axis_total, first_axis, second_axis).map(|size| {
            let min_second = layout_minimum(second, *direction);
            let max_second = (axis_total - 1).saturating_sub(layout_minimum(first, *direction));
            match size {
                SplitSize::Cells(cells) if min_second <= max_second => {
                    SplitSize::Cells(cells.clamp(min_second, max_second))
                }
                _ => size,
            }
        });
        let outcome = match (size, panes.get(second_leaf)) {
            (Some(size), Some(second_state)) if leaf_pane_ids[second_leaf].is_none() => {
                let command = command_for(second_state);
                let used_restore_argv = command.as_ref().is_some_and(|cmd| cmd.used_restore_argv);
                let skip_fixup = skip_domain_fixup(second_state, command.as_ref());
                let spawn_info = restored_spawn_info(second_state, command.as_ref());
                let cwd = resolve_restore_cwd(second_state);
                if let Some(delay) = stagger.next_delay(used_restore_argv, Instant::now()) {
                    smol::Timer::after(delay).await;
                }
                let primary = mux
                    .split_pane(
                        anchor.pane_id(),
                        SplitRequest {
                            direction: *direction,
                            target_is_second: true,
                            top_level: false,
                            size,
                        },
                        SplitSource::Restore {
                            command: command.map(|cmd| cmd.command),
                            command_dir: cwd.clone(),
                            skip_domain_fixup: skip_fixup,
                        },
                        spawn_domain(second_state),
                    )
                    .await;
                match primary {
                    Ok((pane, _)) => {
                        stagger.record_spawn(used_restore_argv, Instant::now());
                        if spawn_info.is_some() {
                            pane.set_spawn_info(spawn_info);
                        }
                        apply_restored_agent_user_vars(mux, &pane, second_state, used_restore_argv);
                        Ok(pane)
                    }
                    Err(err) if used_restore_argv => {
                        log::warn!(
                            "split pane {second_leaf}: agent restore failed ({err:#}); falling back to base shell"
                        );
                        mux.split_pane(
                            anchor.pane_id(),
                            SplitRequest {
                                direction: *direction,
                                target_is_second: true,
                                top_level: false,
                                size,
                            },
                            SplitSource::Restore {
                                command: base_shell_command_for(second_state),
                                command_dir: cwd,
                                skip_domain_fixup: second_state.skip_domain_fixup,
                            },
                            spawn_domain(second_state),
                        )
                        .await
                        .map(|(pane, _)| pane)
                    }
                    Err(err) => Err(err),
                }
            }
            (None, _) => Err(anyhow!(
                "{direction:?} split does not fit in {axis_total} cells"
            )),
            _ => Err(anyhow!("invalid or duplicate split leaf {second_leaf}")),
        };
        let second_pane = match outcome {
            Ok(new_pane) => {
                leaf_pane_ids[second_leaf] = Some(new_pane.pane_id());
                Some(new_pane)
            }
            Err(err) => {
                errors.push(format!("pane {second_leaf}: {err:#}"));
                None
            }
        };
        build_layout_node(mux, panes, first, anchor, leaf_pane_ids, errors, stagger).await;
        if let Some(second_pane) = second_pane {
            build_layout_node(
                mux,
                panes,
                second,
                second_pane,
                leaf_pane_ids,
                errors,
                stagger,
            )
            .await;
        }
    })
}

fn nonempty_cwd(pane: &PaneState) -> Option<String> {
    pane.cwd.clone().filter(|cwd| !cwd.is_empty())
}

/// Resolve a saved working directory for local spawns: if a deleted worktree
/// or temp folder no longer exists, walk up to the nearest existing ancestor
/// (falling back to `$HOME`) so tab restore never fails with `ENOENT`.
fn resolve_restore_cwd(pane: &PaneState) -> Option<String> {
    let raw = nonempty_cwd(pane)?;
    if pane.domain.as_deref().unwrap_or(HOST_DOMAIN) != HOST_DOMAIN {
        return Some(raw);
    }
    let path = Path::new(&raw);
    if path.is_dir() {
        return Some(raw);
    }
    for ancestor in path.ancestors().skip(1) {
        if !ancestor.as_os_str().is_empty() && ancestor.is_dir() {
            log::warn!(
                "restore cwd '{}' no longer exists; falling back to '{}'",
                raw,
                ancestor.display()
            );
            return Some(ancestor.to_string_lossy().into_owned());
        }
    }
    let home = config::HOME_DIR.as_path();
    if home.is_dir() {
        log::warn!(
            "restore cwd '{}' no longer exists; falling back to '{}'",
            raw,
            home.display()
        );
        return Some(home.to_string_lossy().into_owned());
    }
    None
}

/// Build a serializable `TabState` for one tab, returning `None` if no pane in
/// the tab has a local spawn command.
pub(crate) fn snapshot_tab_state(tab: &Arc<Tab>, skipped: &mut usize) -> Option<TabState> {
    let title = tab.get_title();
    let root = tab.layout_node()?;
    let active_pane = tab.get_active_pane()?;
    let zoomed_pane = tab.get_zoomed_pane();
    // The topological index is what active/zoom positions refer to; the saved
    // preorder indices are recomputed after pruning.
    let positioned = tab.iter_panes_ignoring_zoom();
    let index_of: HashMap<PaneId, usize> = positioned
        .iter()
        .map(|pane| (pane.pane.pane_id(), pane.index))
        .collect();
    let mut pane_slots: Vec<Option<PaneState>> = Vec::new();
    let raw = layout_to_state(&root, &index_of, &mut pane_slots, skipped);
    let pruned = prune_layout(&raw, &|index| {
        pane_slots.get(index).is_some_and(|slot| slot.is_some())
    })?;
    let mut mapping = HashMap::new();
    let mut panes = Vec::new();
    let layout = compact_layout(&pruned, &pane_slots, &mut mapping, &mut panes);
    let layout = match layout {
        LayoutNode::Leaf(_) => None,
        other => Some(other),
    };
    let zoomed_index = zoomed_pane
        .as_ref()
        .and_then(|pane| index_of.get(&pane.pane_id()).copied());
    let active_index = zoomed_index.or_else(|| index_of.get(&active_pane.pane_id()).copied());
    let (active_pane, zoomed) = match zoomed_index.and_then(|index| mapping.get(&index)) {
        // Zoom shows the zoomed pane; make it the active pane.
        Some(index) => (*index, true),
        None => (
            active_index
                .and_then(|index| mapping.get(&index))
                .copied()
                .unwrap_or(0),
            false,
        ),
    };
    let zone = tab.get_zone();
    Some(TabState {
        title,
        pane: None,
        panes,
        layout,
        active_pane,
        zoomed,
        zone,
        pin_id: tab.get_pin_id(),
        group_id: if zone == TabZone::Normal {
            tab.get_group_id()
        } else {
            None
        },
        meta: tab.copy_meta(),
    })
}

pub(crate) struct RestoredTabOutcome {
    pub tab: Arc<Tab>,
    pub window_id: WindowId,
    pub panes: usize,
    pub failed_panes: usize,
    pub errors: Vec<String>,
    pub complete: bool,
}

pub(crate) async fn restore_tab_into_window(
    mux: &Mux,
    saved_tab: &TabState,
    target_window: Option<WindowId>,
    workspace: &str,
    stagger: &mut AgentRestoreStagger,
) -> Result<RestoredTabOutcome> {
    let root_leaf = saved_tab.layout.as_ref().map_or(0, first_leaf);
    let root_state = saved_tab
        .panes
        .get(root_leaf)
        .ok_or_else(|| anyhow!("missing root pane {root_leaf}"))?;
    let command = command_for(root_state);
    let used_restore_argv = command.as_ref().is_some_and(|cmd| cmd.used_restore_argv);
    let skip_fixup = skip_domain_fixup(root_state, command.as_ref());
    let spawn_info = restored_spawn_info(root_state, command.as_ref());
    let cwd = resolve_restore_cwd(root_state);
    if let Some(delay) = stagger.next_delay(used_restore_argv, Instant::now()) {
        smol::Timer::after(delay).await;
    }
    let size = config::configuration().initial_size(0, None);
    let (tab, pane, window_id, effective_used_restore_argv) = match mux
        .spawn_tab_for_restore(
            target_window,
            spawn_domain(root_state),
            command.map(|cmd| cmd.command),
            cwd.clone(),
            size,
            workspace.to_string(),
            skip_fixup,
        )
        .await
    {
        Ok((tab, pane, window_id)) => (tab, pane, window_id, used_restore_argv),
        Err(err) if used_restore_argv => {
            log::warn!(
                "root pane {root_leaf}: agent restore failed ({err:#}); falling back to base shell"
            );
            let (tab, pane, window_id) = mux
                .spawn_tab_for_restore(
                    target_window,
                    spawn_domain(root_state),
                    base_shell_command_for(root_state),
                    cwd,
                    size,
                    workspace.to_string(),
                    root_state.skip_domain_fixup,
                )
                .await
                .with_context(|| format!("root pane {root_leaf} fallback"))?;
            (tab, pane, window_id, false)
        }
        Err(err) => return Err(err).with_context(|| format!("root pane {root_leaf}")),
    };
    stagger.record_spawn(effective_used_restore_argv, Instant::now());
    tab.set_title(&saved_tab.title);
    tab.set_zone_raw(saved_tab.zone);
    tab.set_pin_id(saved_tab.pin_id.clone());
    tab.set_group_id_raw(if saved_tab.zone == TabZone::Normal {
        saved_tab.group_id.clone()
    } else {
        None
    });
    if !saved_tab.meta.is_empty() {
        tab.replace_meta(saved_tab.meta.clone());
    }
    if effective_used_restore_argv && spawn_info.is_some() {
        pane.set_spawn_info(spawn_info);
    }
    apply_restored_agent_user_vars(mux, &pane, root_state, effective_used_restore_argv);
    let mut leaf_pane_ids = vec![None; saved_tab.panes.len()];
    leaf_pane_ids[root_leaf] = Some(pane.pane_id());
    let mut split_errors = Vec::new();
    if let Some(layout) = &saved_tab.layout {
        build_layout_node(
            mux,
            &saved_tab.panes,
            layout,
            pane,
            &mut leaf_pane_ids,
            &mut split_errors,
            stagger,
        )
        .await;
    }
    let pane_count = leaf_pane_ids.iter().flatten().count();
    let missing = saved_tab.panes.len().saturating_sub(pane_count);
    let complete = missing == 0 && split_errors.is_empty();
    let target_pane = leaf_pane_ids
        .get(saved_tab.active_pane)
        .copied()
        .flatten()
        .or_else(|| leaf_pane_ids.iter().copied().flatten().next());
    if let Some(position) = tab
        .iter_panes_ignoring_zoom()
        .iter()
        .position(|positioned| Some(positioned.pane.pane_id()) == target_pane)
    {
        tab.set_active_idx(position);
    }
    if saved_tab.zoomed && tab.get_zoomed_pane().is_none() {
        tab.toggle_zoom();
    }
    Ok(RestoredTabOutcome {
        tab,
        window_id,
        panes: pane_count,
        failed_panes: missing,
        errors: split_errors,
        complete,
    })
}

impl Mux {
    pub async fn save_workspace(&self, path: &Path) -> Result<SaveSummary> {
        let _operation = self.session_operation.lock().await;
        let mut state = SessionState::new();
        state.active_workspace = Some(self.active_workspace());
        let mut window_ids = self.iter_windows();
        window_ids.sort();
        let mut skipped = 0usize;

        for window_id in window_ids {
            let window = self
                .get_window(window_id)
                .ok_or_else(|| anyhow!("window {window_id} disappeared while saving"))?;
            let active_tab_idx = window.get_active_tab_idx();
            let mut tabs = Vec::new();
            let mut saved_active_tab = None;
            for (tab_idx, tab) in window.iter_tabs().enumerate() {
                let Some(tab_state) = snapshot_tab_state(tab, &mut skipped) else {
                    log::warn!(
                        "save workspace: skipping tab {:?}; no pane has a local spawn command",
                        tab.get_title()
                    );
                    continue;
                };
                if tab_idx == active_tab_idx {
                    saved_active_tab = Some(tabs.len());
                }
                tabs.push(tab_state);
            }
            if tabs.is_empty() {
                continue;
            }
            let referenced_groups: std::collections::HashSet<&str> = tabs
                .iter()
                .filter_map(|t| t.group_id.as_deref())
                .collect();
            let groups = window
                .ordered_groups()
                .into_iter()
                .filter(|g| referenced_groups.contains(g.id.as_str()))
                .collect();
            state.windows.push(WindowState {
                workspace: window.get_workspace().to_string(),
                // Pruning can drop or reorder tabs; prefer the saved position
                // of the active tab, then clamp into the surviving range.
                active_tab: saved_active_tab.unwrap_or_else(|| active_tab_idx.min(tabs.len() - 1)),
                tabs,
                groups,
            });
        }

        if skipped > 0 {
            log::warn!(
                "save workspace: skipped {skipped} pane(s) without a local spawn command (ssh/tmux)"
            );
        }
        if skipped > 0 && state.windows.is_empty() {
            anyhow::bail!(
                "no panes could be saved ({skipped} unsupported); keeping the prior snapshot"
            );
        }
        let pane_count = state
            .windows
            .iter()
            .flat_map(|window| &window.tabs)
            .map(|tab| tab.panes.len())
            .sum();
        write_json(path, &state)?;
        Ok(SaveSummary {
            path: path.to_path_buf(),
            windows: state.windows.len(),
            tabs: state.windows.iter().map(|window| window.tabs.len()).sum(),
            panes: pane_count,
            skipped,
        })
    }

    pub async fn restore_workspace(
        &self,
        path: &Path,
        target_window: Option<crate::window::WindowId>,
        replace: bool,
    ) -> Result<RestoreSummary> {
        let _operation = self.session_operation.lock().await;
        let state = read_json(path)?;
        let target_window = match target_window {
            Some(id) => Some(id),
            None => match self.iter_windows().as_slice() {
                [id] => Some(*id),
                windows if replace && windows.len() > 1 => anyhow::bail!(
                    "restore-workspace --replace requires --window-id when more than one window exists"
                ),
                _ => None,
            },
        };
        let target_before = target_window
            .map(|id| {
                let window = self
                    .get_window(id)
                    .ok_or_else(|| anyhow!("no such window {id}"))?;
                let tabs = window
                    .iter_tabs()
                    .map(|tab| tab.tab_id())
                    .collect::<Vec<_>>();
                let active = window.get_active_tab().map(|tab| tab.tab_id());
                Ok::<_, anyhow::Error>((tabs, active))
            })
            .transpose()?;
        let mut summary = RestoreSummary::default();
        let mut restored_workspaces = Vec::new();
        let mut replacement_workspace = None;
        let mut agent_stagger =
            AgentRestoreStagger::new(AGENT_RESTORE_STAGGER, MAX_AGENT_RESTORE_STAGGER_TOTAL);
        for (window_index, saved_window) in state.windows.iter().enumerate() {
            let mut current_window = if window_index == 0 {
                target_window
            } else {
                None
            };
            let replacing_here = replace && current_window.is_some();
            let workspace = if saved_window.workspace.is_empty() {
                crate::DEFAULT_WORKSPACE
            } else {
                &saved_window.workspace
            };
            let mut restored_tabs = Vec::new();
            let mut window_panes = 0;
            let mut complete = !saved_window.tabs.is_empty();
            if saved_window.tabs.is_empty() {
                summary.failed += 1;
                summary.report(format!("window {window_index} has no tabs"));
            }
            for (tab_index, saved_tab) in saved_window.tabs.iter().enumerate() {
                let outcome = match restore_tab_into_window(
                    self,
                    saved_tab,
                    current_window,
                    workspace,
                    &mut agent_stagger,
                )
                .await
                {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        summary.failed += 1;
                        summary.failed_panes += saved_tab.panes.len().max(1);
                        complete = false;
                        summary.report(format!("window {window_index} tab {tab_index}: {err:#}"));
                        continue;
                    }
                };
                if !outcome.complete {
                    summary.failed_panes += outcome.failed_panes;
                    complete = false;
                    if outcome.errors.is_empty() {
                        summary.report(format!(
                            "window {window_index} tab {tab_index}: layout omitted {} pane(s)",
                            outcome.failed_panes
                        ));
                    }
                    for error in outcome.errors {
                        summary.report(format!("window {window_index} tab {tab_index}: {error}"));
                    }
                    if outcome.failed_panes == 0 {
                        summary.failed += 1;
                    }
                }
                current_window = Some(outcome.window_id);
                restored_tabs.push((tab_index, outcome.tab.tab_id()));
                window_panes += outcome.panes;
            }

            let Some(window_id) = current_window else {
                continue;
            };
            if replacing_here {
                let (old_tabs, old_active) = target_before.as_ref().unwrap();
                if restored_tabs
                    .iter()
                    .any(|(_, tab_id)| self.window_containing_tab(*tab_id) != Some(window_id))
                {
                    complete = false;
                    summary.failed += 1;
                    summary.report(format!(
                        "a restored tab left window {window_id} before replacement"
                    ));
                }
                if !complete {
                    summary.failed_panes += window_panes;
                    for (_, tab_id) in restored_tabs {
                        if self.window_containing_tab(tab_id) == Some(window_id) {
                            self.remove_tab(tab_id);
                        }
                    }
                    if let (Some(mut window), Some(tab_id)) =
                        (self.get_window_mut(window_id), old_active)
                    {
                        if let Some(index) = window.get_tab_idx_for_id(*tab_id) {
                            window.remember_and_set_active_tab_idx(index);
                        }
                    }
                    summary.report(format!("kept original tabs in window {window_id} because its restore was incomplete"));
                    continue;
                }
                // Release any pin leases held by replaced tabs before removing them.
                self.release_pins_for_tab_ids(window_id, old_tabs);
                // Tabs may have been moved while a domain callback was pending.
                // Replace only tabs still belonging to the original window.
                for &tab_id in old_tabs {
                    if self.window_containing_tab(tab_id) == Some(window_id) {
                        self.remove_tab(tab_id);
                    }
                }
                if let Some(mut window) = self.get_window_mut(window_id) {
                    window.set_workspace(workspace);
                }
                replacement_workspace = Some(workspace);
                summary.replaced = true;
            }
            if let Some(mut window) = self.get_window_mut(window_id) {
                for group in &saved_window.groups {
                    window.insert_group_meta(group.clone());
                }
                window.normalize_zone_order();
            }
            self.adopt_restored_pin_leases(window_id);
            if let Some((_, tab_id)) = restored_tabs
                .iter()
                .find(|(index, _)| *index == saved_window.active_tab)
                .or_else(|| restored_tabs.last())
            {
                if let Some(mut window) = self.get_window_mut(window_id) {
                    if let Some(index) = window.get_tab_idx_for_id(*tab_id) {
                        window.remember_and_set_active_tab_idx(index);
                    }
                    restored_workspaces.push(window.get_workspace().to_string());
                }
                summary.windows += 1;
                summary.tabs += restored_tabs.len();
                summary.panes += window_panes;
            }
        }

        self.recompute_pane_count();
        if replace && (target_window.is_none() || summary.replaced) {
            let activate = state
                .active_workspace
                .as_deref()
                .filter(|workspace| restored_workspaces.iter().any(|name| name == *workspace))
                .or(replacement_workspace);
            if let Some(workspace) = activate {
                self.set_active_workspace(workspace);
            }
        }
        self.prune_dead_windows();
        Ok(summary)
    }

    pub async fn close_agent_sessions(&self, timeout: Duration) -> Result<CloseSummary> {
        let _operation = self.session_operation.lock().await;
        // Defend against absurd values from older clients even though the CLI
        // already validates the range.
        let timeout = timeout
            .max(Duration::from_secs(1))
            .min(Duration::from_secs(3600));
        let mut targets = Vec::new();
        for window_id in self.iter_windows() {
            let Some(window) = self.get_window(window_id) else {
                continue;
            };
            for tab in window.iter_tabs() {
                for positioned in tab.iter_panes_ignoring_zoom() {
                    if let Some(identity) = shutdown_identity(&positioned.pane) {
                        targets.push((positioned.pane.pane_id(), identity));
                    }
                }
            }
        }
        let deadline = Instant::now() + timeout;
        let targeted = targets.len();
        // Recheck identity immediately before each input. An Esc or Ctrl+C
        // can exit an agent and expose its shell, or another session can take
        // over the same pane before the next step.
        for (input, delay) in [(b"\x1b".as_slice(), 200), (b"\x03", 250), (b"/exit\r", 0)] {
            targets.retain(|(pane_id, identity)| {
                self.get_pane(*pane_id).is_some_and(|pane| {
                    if shutdown_identity(&pane).as_ref() != Some(identity) {
                        return false;
                    }
                    let mut writer = pane.writer();
                    if let Err(err) = writer.write_all(input).and_then(|()| writer.flush()) {
                        log::warn!("close agent sessions: pane {pane_id}: {err:#}");
                    }
                    true
                })
            });
            if targets.is_empty() {
                break;
            }
            if delay > 0 {
                smol::Timer::after(
                    Duration::from_millis(delay)
                        .min(deadline.saturating_duration_since(Instant::now())),
                )
                .await;
            }
        }
        loop {
            targets.retain(|(pane_id, identity)| {
                self.get_pane(*pane_id)
                    .and_then(|pane| shutdown_identity(&pane))
                    .as_ref()
                    == Some(identity)
            });
            let wait = deadline.saturating_duration_since(Instant::now());
            if targets.is_empty() || wait.is_zero() {
                return Ok(CloseSummary {
                    closed: targeted - targets.len(),
                    remaining: targets.len(),
                });
            }
            smol::Timer::after(wait.min(Duration::from_millis(100))).await;
        }
    }

    pub fn set_user_var(&self, pane_id: PaneId, name: &str, value: Option<&str>) -> Result<()> {
        let pane = self
            .get_pane(pane_id)
            .ok_or_else(|| anyhow!("pane {pane_id} not found"))?;
        pane.set_user_var(name, value);
        // The OSC 1337 path reports changes through the terminal alert
        // handler; the host-side path must do the same so Lua events fire and
        // the GUI repaints immediately.
        self.notify(crate::MuxNotification::Alert {
            pane_id,
            alert: wezterm_term::Alert::SetUserVar {
                name: name.to_string(),
                value: value.unwrap_or("").to_string(),
            },
        });
        Ok(())
    }
}
