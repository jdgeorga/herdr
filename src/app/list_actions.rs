//! List-section action dispatch.
//!
//! A client asks the server to *prepare* an action for a row
//! (`list_section.action.prepare`). The server resolves argv, cwd and the
//! confirmation prompt against the row **once** and freezes them in
//! [`PendingListAction`]; the client then asks to *run* the frozen action
//! (`list_section.action.run`), after showing the prompt if there is one.
//! Nothing downstream re-reads the row: re-resolving after confirmation would
//! be a time-of-check/time-of-use bug (the row may be gone, its id reused, or
//! the config reloaded by then).
//!
//! `std::process::Command` only: tokio's `process` feature is deliberately
//! not enabled (`Cargo.toml`), matching `list_refresh.rs`'s poller.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Instant;

use regex::Regex;

use super::App;
use crate::config::{ActionTarget, ListActionConfig};
use crate::events::AppEvent;
use crate::list_section::protocol::{ParsedGroup, ParsedRow};
use crate::list_section::substitute::{
    resolve_argv, validate_path, validate_token, RowContext, SubstError,
};

/// Cap on prepared-but-not-yet-run actions. A client that prepares and then
/// walks away (closes the dialog) leaves an entry behind; the oldest is
/// dropped first.
const MAX_PENDING_LIST_ACTIONS: usize = 16;

/// An action resolved against a row and frozen, awaiting `run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingListAction {
    pub label: String,
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub target: ActionTarget,
}

/// What `prepare` tells the client: an opaque token to run the frozen action
/// with, and the confirmation prompt to show first, if the action has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparedListAction {
    pub token: String,
    pub label: String,
    pub prompt: Option<String>,
}

impl App {
    /// Resolves a list-section action for `row_id` and freezes it.
    ///
    /// Everything here is resolved against the row **as it exists right
    /// now**: this function is the only place that reads
    /// `self.state.jobs.groups` for an action.
    pub(crate) fn prepare_list_action(
        &mut self,
        row_id: &str,
        action_id: &str,
    ) -> Result<PreparedListAction, String> {
        let row = find_job_row(&self.state.jobs.groups, row_id)
            .ok_or_else(|| "job is no longer listed".to_string())?;
        let config = self
            .state
            .sidebar_list
            .actions
            .iter()
            .find(|action| action.id == action_id)
            .cloned()
            .ok_or_else(|| "action is not configured".to_string())?;
        // Each provider row carries an `actions: [...]` list. That list is
        // AUTHORIZATION: a Done/history row reports `actions: []` precisely so
        // it cannot be acted on. This re-reads the row's *current* list, not
        // whatever the client built its menu from.
        if !row.actions.iter().any(|permitted| permitted == action_id) {
            return Err("action is not permitted for this job".to_string());
        }

        let mut row_ctx = row_context(row);
        let mode = self.state.jobs.mode.clone();

        // `{log}` and `{dir}` must be absolute, canonicalized and existing,
        // checked unconditionally ("tail will happily display any file the
        // user can read"). The canonical value is frozen into `row_ctx` rather
        // than validated and discarded, which closes a TOCTOU gap: if the
        // original symlink path were re-substituted, retargeting the link
        // between validation and execution would change what runs.
        canonicalize_list_row_paths(&mut row_ctx).map_err(|err| err.to_string())?;

        let argv = resolve_argv(&config.command, &row_ctx, &mode).map_err(|err| err.to_string())?;
        validate_list_action_fields(&config, &row_ctx, &mode).map_err(|err| err.to_string())?;
        let cwd = config
            .cwd
            .as_deref()
            .map(|template| resolve_single(template, &row_ctx, &mode))
            .transpose()
            .map_err(|err| err.to_string())?
            .map(PathBuf::from);
        let prompt = config
            .confirm
            .as_deref()
            .map(|template| resolve_single(template, &row_ctx, &mode))
            .transpose()
            .map_err(|err| err.to_string())?;

        self.next_list_action_generation += 1;
        let generation = self.next_list_action_generation;
        while self.list_pending_actions.len() >= MAX_PENDING_LIST_ACTIONS {
            self.list_pending_actions.pop_first();
        }
        self.list_pending_actions.insert(
            generation,
            PendingListAction {
                label: config.label.clone(),
                argv,
                cwd,
                target: config.target,
            },
        );
        Ok(PreparedListAction {
            token: generation.to_string(),
            label: config.label,
            prompt,
        })
    }

    /// Runs the frozen action behind `token`. A background action completes
    /// asynchronously (`AppEvent::ListActionFinished`); an overlay action opens
    /// its pane before returning.
    pub(crate) fn run_list_action(&mut self, token: &str) -> Result<(), String> {
        let pending = token
            .parse::<u64>()
            .ok()
            .and_then(|generation| self.list_pending_actions.remove(&generation))
            .ok_or_else(|| "action is no longer pending".to_string())?;
        match pending.target {
            ActionTarget::Background => {
                self.spawn_list_action_command(pending.label, pending.argv, pending.cwd);
                Ok(())
            }
            ActionTarget::Overlay => {
                self.launch_overlay_list_action(&pending.label, &pending.argv, pending.cwd)
            }
        }
    }

    /// Applies a completed `AppEvent::ListActionFinished`: queues a notice with
    /// the result and forces an immediate re-poll so a successful `cancel` is
    /// reflected without waiting out the refresh interval.
    pub(crate) fn handle_list_action_finished(
        &mut self,
        label: String,
        result: Result<(), String>,
    ) {
        let notice = match result {
            Ok(()) => super::list_notify::ListNotice {
                level: crate::list_section::protocol::NotifyLevel::Ok,
                title: label,
                body: "done".to_string(),
            },
            Err(err) => super::list_notify::ListNotice {
                level: crate::list_section::protocol::NotifyLevel::Fail,
                title: label,
                body: err,
            },
        };
        self.push_list_notice(notice);
        self.mark_list_poll_due(Instant::now());
    }

    fn spawn_list_action_command(
        &mut self,
        label: String,
        argv: Vec<String>,
        cwd: Option<PathBuf>,
    ) {
        let event_tx = self.event_tx.clone();
        std::thread::spawn(move || {
            let result = run_list_action_command(&argv, cwd.as_deref());
            let _ = event_tx.blocking_send(AppEvent::ListActionFinished { label, result });
        });
    }

    /// `target = "overlay"`: opens a real PTY-backed pane running `argv` and
    /// integrates it the way the scrollback caller does.
    fn launch_overlay_list_action(
        &mut self,
        label: &str,
        argv: &[String],
        cwd: Option<PathBuf>,
    ) -> Result<(), String> {
        match self.spawn_overlay_argv_command(argv, cwd, Vec::new(), Vec::new()) {
            Ok((_, new_pane)) => {
                let terminal_id = new_pane.terminal.id.clone();
                self.terminal_runtimes
                    .insert(terminal_id.clone(), new_pane.runtime);
                self.state
                    .remove_alias_shadowed_by_new_pane(new_pane.pane_id);
                self.state.terminals.insert(terminal_id, new_pane.terminal);
                Ok(())
            }
            Err(err) => Err(format!("failed to open {label}: {err}")),
        }
    }
}

fn find_job_row<'a>(groups: &'a [ParsedGroup], row_id: &str) -> Option<&'a ParsedRow> {
    groups
        .iter()
        .flat_map(|group| &group.rows)
        .find(|row| row.id == row_id)
}

fn row_context(row: &ParsedRow) -> RowContext {
    RowContext {
        id: row.id.clone(),
        cells: row.cells.clone(),
        vars: row
            .vars
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    }
}

/// Resolves a single (non-argv) template string, such as an action's `cwd`
/// or `confirm` prompt, by reusing `resolve_argv`'s tested expansion: a
/// throwaway `argv[0]` absorbs the "no substitution in position 0" rule
/// (irrelevant here, since it's discarded), so only `template` itself is
/// ever expanded.
fn resolve_single(template: &str, row: &RowContext, mode: &str) -> Result<String, SubstError> {
    let resolved = resolve_argv(&["_".to_string(), template.to_string()], row, mode)?;
    Ok(resolved.into_iter().nth(1).unwrap_or_default())
}

/// Per-action `validate` regexes (design doc: "Per-action validation: `{id}`
/// for `cancel` must match... Not one generic regex for everything"). Each
/// key names a token (`id`, `cellN`, or a `vars` name); the value is a regex
/// the resolved value must match.
fn validate_list_action_fields(
    config: &ListActionConfig,
    row: &RowContext,
    mode: &str,
) -> Result<(), SubstError> {
    for (field, pattern) in &config.validate {
        let value = resolve_single(&format!("{{{field}}}"), row, mode)?;
        let regex = Regex::new(pattern).map_err(|_| SubstError::ValidationFailed {
            value: value.clone(),
        })?;
        validate_token(&value, &regex)?;
    }
    Ok(())
}

/// Design doc's Security section: "{log} and {dir} must be absolute,
/// canonicalized, and existing." Rewrites `row.vars["log"]`/`["dir"]` in
/// place to `validate_path`'s canonicalized result -- not just checking it
/// and discarding it -- so every downstream substitution (argv, cwd,
/// confirm prompt) resolves against the canonical path rather than the
/// provider's original, potentially-symlinked one (finding: "canonicalized
/// paths are validated then discarded... the caller drops it and freezes
/// the ORIGINAL symlink path into argv/cwd").
fn canonicalize_list_row_paths(row: &mut RowContext) -> Result<(), SubstError> {
    for name in ["log", "dir"] {
        if let Some(value) = row.vars.get(name) {
            let canonical = validate_path(value)?;
            row.vars
                .insert(name.to_string(), canonical.to_string_lossy().into_owned());
        }
    }
    Ok(())
}

/// Runs a resolved action command to completion, blocking the calling
/// (detached) thread. No timeout or process-group handling: the design doc
/// only requires those for the polling subprocess ("Subprocess
/// requirements", under "Polling"), not for one-shot actions like `scancel`.
fn run_list_action_command(argv: &[String], cwd: Option<&std::path::Path>) -> Result<(), String> {
    let Some((program, args)) = argv.split_first() else {
        return Err("action command is empty".to_string());
    };
    let mut command = Command::new(program);
    command.args(args);
    command.stdin(Stdio::null());
    command.stdout(Stdio::null());
    command.stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }

    let output = match command.output() {
        Ok(output) => output,
        Err(err) => return Err(format!("failed to run: {err}")),
    };
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    if stderr.is_empty() {
        Err(format!("exited with {}", output.status))
    } else {
        Err(stderr.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::list_section::protocol::RowStyle;
    use std::collections::BTreeMap;

    fn row(id: &str, cells: &[&str], vars: &[(&str, &str)]) -> ParsedRow {
        row_with_actions(id, cells, vars, &[])
    }

    fn row_with_actions(
        id: &str,
        cells: &[&str],
        vars: &[(&str, &str)],
        actions: &[&str],
    ) -> ParsedRow {
        ParsedRow {
            id: id.to_string(),
            cells: cells.iter().map(|c| c.to_string()).collect(),
            style: RowStyle::Normal,
            vars: vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<BTreeMap<_, _>>(),
            actions: actions.iter().map(|a| a.to_string()).collect(),
        }
    }

    #[test]
    fn find_job_row_searches_across_groups() {
        let groups = vec![
            ParsedGroup {
                id: "running".to_string(),
                label: "Running".to_string(),
                rows: vec![row("1", &[], &[])],
            },
            ParsedGroup {
                id: "queued".to_string(),
                label: "Queued".to_string(),
                rows: vec![row("2", &[], &[])],
            },
        ];
        assert_eq!(find_job_row(&groups, "2").map(|r| r.id.as_str()), Some("2"));
        assert!(find_job_row(&groups, "missing").is_none());
    }

    #[test]
    fn resolve_single_expands_a_scalar_template() {
        let ctx = RowContext {
            id: "55241874".to_string(),
            cells: vec!["ued".to_string()],
            vars: [("dir".to_string(), "/pscratch/sd/j/jdgeorga/ued".to_string())]
                .into_iter()
                .collect(),
        };
        assert_eq!(
            resolve_single("{dir}", &ctx, "live").unwrap(),
            "/pscratch/sd/j/jdgeorga/ued"
        );
        assert_eq!(
            resolve_single("cancel {id} ({cell0})?", &ctx, "live").unwrap(),
            "cancel 55241874 (ued)?"
        );
    }

    #[test]
    fn validate_list_action_fields_accepts_matching_job_id() {
        let config = ListActionConfig {
            id: "cancel".to_string(),
            validate: [(
                "id".to_string(),
                r"^[0-9]+(_[0-9]+)?(\+[0-9]+)?$".to_string(),
            )]
            .into_iter()
            .collect(),
            ..ListActionConfig::default()
        };
        let ctx = RowContext {
            id: "55241874".to_string(),
            cells: vec![],
            vars: Default::default(),
        };
        assert!(validate_list_action_fields(&config, &ctx, "live").is_ok());
    }

    #[test]
    fn validate_list_action_fields_rejects_adversarial_job_id() {
        let config = ListActionConfig {
            id: "cancel".to_string(),
            validate: [(
                "id".to_string(),
                r"^[0-9]+(_[0-9]+)?(\+[0-9]+)?$".to_string(),
            )]
            .into_iter()
            .collect(),
            ..ListActionConfig::default()
        };
        let ctx = RowContext {
            id: "-A".to_string(),
            cells: vec![],
            vars: Default::default(),
        };
        assert!(matches!(
            validate_list_action_fields(&config, &ctx, "live"),
            Err(SubstError::ValidationFailed { .. })
        ));
    }

    #[test]
    fn canonicalize_list_row_paths_rejects_relative_log() {
        let mut ctx = RowContext {
            id: "1".to_string(),
            cells: vec![],
            vars: [("log".to_string(), "slurm-1.out".to_string())]
                .into_iter()
                .collect(),
        };
        assert!(matches!(
            canonicalize_list_row_paths(&mut ctx),
            Err(SubstError::PathNotAbsolute { .. })
        ));
    }

    #[test]
    fn canonicalize_list_row_paths_accepts_absent_vars() {
        let mut ctx = RowContext {
            id: "1".to_string(),
            cells: vec![],
            vars: Default::default(),
        };
        assert!(canonicalize_list_row_paths(&mut ctx).is_ok());
    }

    /// Finding 7: the canonicalized value must actually replace the
    /// original in `row.vars`, not just be checked and discarded -- a
    /// symlink retargeted between validation and execution must not change
    /// what runs, since everything downstream (argv, cwd, confirm prompt)
    /// substitutes from `row.vars` after this call.
    #[test]
    fn canonicalize_list_row_paths_rewrites_the_var_to_the_canonical_path() {
        let dir = std::env::temp_dir().join(format!(
            "herdr-list-actions-canon-test-{}-{}",
            std::process::id(),
            "rewrite"
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let real_file = dir.join("real.out");
        std::fs::write(&real_file, b"x").expect("write real file");

        #[cfg(unix)]
        {
            let link = dir.join("link.out");
            std::os::unix::fs::symlink(&real_file, &link).expect("create symlink");
            let mut ctx = RowContext {
                id: "1".to_string(),
                cells: vec![],
                vars: [("log".to_string(), link.to_string_lossy().into_owned())]
                    .into_iter()
                    .collect(),
            };
            canonicalize_list_row_paths(&mut ctx).expect("symlink to an existing file resolves");
            let canonical_real = std::fs::canonicalize(&real_file).expect("canonicalize real file");
            assert_eq!(
                ctx.vars["log"],
                canonical_real.to_string_lossy().into_owned(),
                "row.vars must hold the canonical target, not the original symlink path"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_list_action_command_reports_nonzero_exit() {
        let argv = vec!["false".to_string()];
        let err = run_list_action_command(&argv, None).unwrap_err();
        assert!(err.contains("exited"));
    }

    #[test]
    fn run_list_action_command_reports_success() {
        let argv = vec!["true".to_string()];
        assert!(run_list_action_command(&argv, None).is_ok());
    }

    #[test]
    fn run_list_action_command_surfaces_stderr_on_failure() {
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "echo boom >&2; exit 1".to_string(),
        ];
        let err = run_list_action_command(&argv, None).unwrap_err();
        assert_eq!(err, "boom");
    }

    // -- App::prepare_list_action / run_list_action end-to-end -----------

    fn test_app_with_job(action: ListActionConfig, job_row: ParsedRow) -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.sidebar_list.actions = vec![action];
        app.state.jobs.groups = vec![ParsedGroup {
            id: "running".to_string(),
            label: "Running".to_string(),
            rows: vec![job_row],
        }];
        app
    }

    fn cancel_action_config() -> ListActionConfig {
        ListActionConfig {
            id: "cancel".to_string(),
            label: "Cancel job".to_string(),
            command: vec!["scancel".to_string(), "--".to_string(), "{id}".to_string()],
            confirm: Some("Cancel job {id} ({cell0})?".to_string()),
            validate: [(
                "id".to_string(),
                r"^[0-9]+(_[0-9]+)?(\+[0-9]+)?$".to_string(),
            )]
            .into_iter()
            .collect(),
            ..ListActionConfig::default()
        }
    }

    fn tail_action_config(confirm: Option<&str>) -> ListActionConfig {
        ListActionConfig {
            id: "tail".to_string(),
            label: "Tail log".to_string(),
            command: vec![
                "tail".to_string(),
                "-f".to_string(),
                "--".to_string(),
                "{log}".to_string(),
            ],
            confirm: confirm.map(str::to_string),
            target: ActionTarget::Overlay,
            ..ListActionConfig::default()
        }
    }

    #[test]
    fn prepare_returns_the_prompt_and_freezes_argv() {
        let mut app = test_app_with_job(
            cancel_action_config(),
            row_with_actions("55241874", &["ued"], &[], &["cancel"]),
        );

        let prepared = app.prepare_list_action("55241874", "cancel").unwrap();

        assert_eq!(prepared.label, "Cancel job");
        assert_eq!(
            prepared.prompt.as_deref(),
            Some("Cancel job 55241874 (ued)?")
        );
        let generation: u64 = prepared.token.parse().unwrap();
        let pending = app.list_pending_actions.get(&generation).unwrap();
        assert_eq!(
            pending.argv,
            vec![
                "scancel".to_string(),
                "--".to_string(),
                "55241874".to_string()
            ]
        );
        assert_eq!(pending.target, ActionTarget::Background);
    }

    #[test]
    fn the_frozen_argv_survives_the_row_vanishing() {
        let mut app = test_app_with_job(
            cancel_action_config(),
            row_with_actions("55241874", &["ued"], &[], &["cancel"]),
        );
        let prepared = app.prepare_list_action("55241874", "cancel").unwrap();
        // A later poll drops the row, as would a config reload; the frozen
        // action is unaffected.
        app.state.jobs.groups.clear();
        app.state.sidebar_list.actions.clear();
        let generation: u64 = prepared.token.parse().unwrap();
        assert_eq!(
            app.list_pending_actions[&generation].argv.last().unwrap(),
            "55241874"
        );
    }

    #[test]
    fn prepare_refuses_a_row_that_has_vanished() {
        let mut app = test_app_with_job(
            cancel_action_config(),
            row_with_actions("55241874", &["ued"], &[], &["cancel"]),
        );
        assert_eq!(
            app.prepare_list_action("missing", "cancel").unwrap_err(),
            "job is no longer listed"
        );
        assert!(app.list_pending_actions.is_empty());
    }

    #[test]
    fn prepare_refuses_an_unconfigured_action_id() {
        let mut app = test_app_with_job(
            cancel_action_config(),
            row_with_actions("1", &[], &[], &["cancel", "nuke"]),
        );
        assert_eq!(
            app.prepare_list_action("1", "nuke").unwrap_err(),
            "action is not configured"
        );
    }

    #[test]
    fn prepare_refuses_an_adversarial_job_id_without_freezing_anything() {
        let mut app = test_app_with_job(
            cancel_action_config(),
            row_with_actions("-A", &["ued"], &[], &["cancel"]),
        );
        assert!(app.prepare_list_action("-A", "cancel").is_err());
        assert!(app.list_pending_actions.is_empty());
    }

    /// A Done/history row reports `actions: []` precisely so it cannot be
    /// cancelled. Authorization comes from the row, not just the config.
    #[test]
    fn prepare_refuses_a_row_with_no_authorized_actions() {
        let mut app = test_app_with_job(cancel_action_config(), row("55241874", &["ued"], &[]));
        assert_eq!(
            app.prepare_list_action("55241874", "cancel").unwrap_err(),
            "action is not permitted for this job"
        );
    }

    #[test]
    fn prepare_refuses_an_action_the_row_does_not_authorize() {
        let mut app = test_app_with_job(
            tail_action_config(None),
            row_with_actions("1", &[], &[], &["cancel"]),
        );
        assert_eq!(
            app.prepare_list_action("1", "tail").unwrap_err(),
            "action is not permitted for this job"
        );
    }

    #[test]
    fn prepare_refuses_a_non_absolute_log_path() {
        let mut app = test_app_with_job(
            tail_action_config(None),
            row_with_actions("1", &[], &[("log", "relative/slurm-1.out")], &["tail"]),
        );
        assert!(app.prepare_list_action("1", "tail").is_err());
    }

    /// The argv frozen for a symlinked log must hold the canonical path, not
    /// the link the provider reported.
    #[cfg(unix)]
    #[test]
    fn prepare_freezes_the_canonical_path_not_the_symlink() {
        let dir = std::env::temp_dir().join(format!(
            "herdr-list-actions-canon-test-{}-{}",
            std::process::id(),
            "e2e"
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let real_file = dir.join("real.out");
        std::fs::write(&real_file, b"x").expect("write real file");
        let link = dir.join("link.out");
        std::os::unix::fs::symlink(&real_file, &link).expect("create symlink");
        let canonical_real = std::fs::canonicalize(&real_file).expect("canonicalize real file");

        let mut app = test_app_with_job(
            tail_action_config(Some("Tail {log}?")),
            row_with_actions("1", &[], &[("log", link.to_str().unwrap())], &["tail"]),
        );

        let prepared = app.prepare_list_action("1", "tail").unwrap();
        let generation: u64 = prepared.token.parse().unwrap();
        assert_eq!(
            app.list_pending_actions[&generation].argv,
            vec![
                "tail".to_string(),
                "-f".to_string(),
                "--".to_string(),
                canonical_real.to_string_lossy().into_owned(),
            ],
            "argv must be frozen from the canonical path, not the original symlink"
        );
        assert_eq!(
            app.list_pending_actions[&generation].target,
            ActionTarget::Overlay
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_consumes_the_token_once() {
        let mut app = test_app_with_job(
            cancel_action_config(),
            row_with_actions("55241874", &["ued"], &[], &["cancel"]),
        );
        let prepared = app.prepare_list_action("55241874", "cancel").unwrap();
        // `scancel` is absent in CI; the spawn itself succeeds and the
        // failure arrives later as an event, so the first run is accepted.
        assert!(app.run_list_action(&prepared.token).is_ok());
        assert_eq!(
            app.run_list_action(&prepared.token).unwrap_err(),
            "action is no longer pending"
        );
        assert_eq!(
            app.run_list_action("not-a-token").unwrap_err(),
            "action is no longer pending"
        );
    }

    #[test]
    fn pending_actions_are_bounded() {
        let mut app = test_app_with_job(
            cancel_action_config(),
            row_with_actions("1", &["a"], &[], &["cancel"]),
        );
        for _ in 0..MAX_PENDING_LIST_ACTIONS + 5 {
            app.prepare_list_action("1", "cancel").unwrap();
        }
        assert_eq!(app.list_pending_actions.len(), MAX_PENDING_LIST_ACTIONS);
    }

    #[test]
    fn a_finished_action_queues_a_notice_and_requests_a_repoll() {
        let mut app = test_app_with_job(
            cancel_action_config(),
            row_with_actions("1", &["a"], &[], &["cancel"]),
        );
        app.handle_list_action_finished("Cancel job".to_string(), Ok(()));
        app.handle_list_action_finished("Cancel job".to_string(), Err("denied".to_string()));
        let notices = app.take_list_notices();
        assert_eq!(notices.len(), 2);
        assert_eq!(notices[0].body, "done");
        assert_eq!(
            notices[1].level,
            crate::list_section::protocol::NotifyLevel::Fail
        );
        assert_eq!(notices[1].body, "denied");
    }
}
