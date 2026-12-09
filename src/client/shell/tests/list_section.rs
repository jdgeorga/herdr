use super::*;
use crate::api::schema::{Method, ResponseResult};
use crate::protocol::endpoint::{
    EndpointListSection, ListSectionActionView, ListSectionAlign, ListSectionColumn,
    ListSectionGroup, ListSectionRow, ListSectionView,
};
use crossterm::event::{MouseButton, MouseEventKind};

fn view() -> ListSectionView {
    ListSectionView {
        title: Some("JOBS".into()),
        summary: Some("2R 1Q".into()),
        mode: "live".into(),
        modes: vec!["live".into(), "history".into()],
        collapsed_default: false,
        max_visible_rows: 12,
        columns: vec![
            ListSectionColumn {
                width: None,
                align: ListSectionAlign::Left,
            },
            ListSectionColumn {
                width: Some(7),
                align: ListSectionAlign::Right,
            },
        ],
        styles: [("normal".to_string(), "#ebdbb2".to_string())]
            .into_iter()
            .collect(),
        stale: false,
        last_success_label: None,
        last_error: None,
        groups: vec![ListSectionGroup {
            id: "running".into(),
            label: "Running".into(),
            rows: vec![
                ListSectionRow {
                    id: "100".into(),
                    cells: vec!["ued".into(), "1:23:45".into()],
                    style: "normal".into(),
                    actions: vec!["cancel".into(), "tail".into()],
                },
                ListSectionRow {
                    id: "101".into(),
                    cells: vec!["done".into(), "0:01:00".into()],
                    style: "normal".into(),
                    actions: vec![],
                },
            ],
        }],
        actions: vec![
            ListSectionActionView {
                id: "cancel".into(),
                label: "Cancel job".into(),
            },
            ListSectionActionView {
                id: "tail".into(),
                label: "Tail log".into(),
            },
        ],
    }
}

fn state_with(view: Option<ListSectionView>) -> ClientShellState {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface());
    state.set_endpoint_list_section(
        &ClientEndpointId::Local,
        0,
        EndpointListSection {
            boot_id: "boot-1".into(),
            revision: 1,
            section: view,
        },
    );
    state.compose(106, 40).unwrap();
    state
}

fn mouse(
    state: &mut ClientShellState,
    kind: MouseEventKind,
    point: (u16, u16),
) -> ClientShellInput {
    state.handle_raw_events(vec![crate::raw_input::RawInputEvent::Mouse(MouseEvent {
        kind,
        column: point.0,
        row: point.1,
        modifiers: KeyModifiers::empty(),
    })])
}

fn left_click(state: &mut ClientShellState, rect: Rect) -> ClientShellInput {
    mouse(
        state,
        MouseEventKind::Down(MouseButton::Left),
        (rect.x, rect.y),
    )
}

fn row_rect(state: &ClientShellState, id: &str) -> Rect {
    state
        .hits
        .list_section
        .rows
        .iter()
        .find(|hit| hit.row_id == id)
        .unwrap_or_else(|| panic!("no hit for {id}"))
        .rect
}

fn endpoint_methods(outcome: &ClientShellInput) -> Vec<&Method> {
    outcome
        .actions
        .iter()
        .filter_map(|action| match action {
            ClientShellAction::Endpoint { request, .. } => Some(&request.method),
            _ => None,
        })
        .collect()
}

#[test]
fn the_section_renders_in_the_sidebar_with_hit_targets() {
    let mut state = state_with(Some(view()));
    let frame = state.compose(106, 40).unwrap();
    let text = frame_rows(&frame).join("\n");
    assert!(text.contains("JOBS"), "{text}");
    assert!(text.contains("ued"));
    assert!(text.contains("[live|history]"));
    let hits = &state.hits.list_section;
    assert!(!hits.rect.is_empty());
    // The section sits above the toggle row, below Spaces and Agents.
    assert!(hits.rect.bottom() < 40);
    assert!(hits.rect.y > state.hits.sidebar_section_divider.y);
    assert!(state.hits.sidebar_sections.bottom() <= hits.rect.y);
}

#[test]
fn no_section_means_the_sidebar_is_untouched() {
    let mut state = state_with(None);
    state.compose(106, 40).unwrap();
    assert!(state.hits.list_section.rect.is_empty());
    assert!(state.hits.list_section.rows.is_empty());
}

#[test]
fn a_projection_for_another_boot_is_not_shown() {
    let mut state = state_with(Some(view()));
    state.set_endpoint_list_section(
        &ClientEndpointId::Local,
        0,
        EndpointListSection {
            boot_id: "boot-2".into(),
            revision: 2,
            section: Some(view()),
        },
    );
    state.compose(106, 40).unwrap();
    assert!(state.hits.list_section.rect.is_empty());
}

#[test]
fn header_click_collapses_and_expands_the_section() {
    let mut state = state_with(Some(view()));
    let header = Rect::new(
        state.hits.list_section.rect.x + 4,
        state.hits.list_section.rect.y,
        1,
        1,
    );
    let outcome = left_click(&mut state, header);
    assert!(outcome.repaint);
    state.compose(106, 40).unwrap();
    assert_eq!(state.hits.list_section.rect.height, 1);
    assert!(state.hits.list_section.rows.is_empty());
    let header = state.hits.list_section.rect;
    left_click(&mut state, header);
    state.compose(106, 40).unwrap();
    assert!(state.hits.list_section.rect.height > 1);
}

#[test]
fn mode_toggle_asks_the_server_for_the_next_mode() {
    let mut state = state_with(Some(view()));
    let toggle = state.hits.list_section.mode_toggle;
    assert!(toggle.width > 0);
    let outcome = left_click(&mut state, toggle);
    let methods = endpoint_methods(&outcome);
    assert!(
        matches!(methods.as_slice(), [Method::ListSectionModeSet(params)] if params.mode == "history"),
        "{methods:?}"
    );
}

#[test]
fn clicking_a_row_selects_it_and_a_group_header_collapses_the_group() {
    let mut state = state_with(Some(view()));
    let row = row_rect(&state, "100");
    left_click(&mut state, row);
    assert_eq!(state.list_ui.selected_row.as_deref(), Some("100"));

    let group = row_rect(&state, "running");
    left_click(&mut state, group);
    state.compose(106, 40).unwrap();
    assert!(state
        .hits
        .list_section
        .rows
        .iter()
        .all(|hit| hit.row_id != "100"));
}

#[test]
fn right_click_offers_only_the_actions_the_row_authorizes() {
    let mut state = state_with(Some(view()));
    let row = row_rect(&state, "100");
    mouse(
        &mut state,
        MouseEventKind::Down(MouseButton::Right),
        (row.x, row.y),
    );
    let Some(ClientShellOverlay::ContextMenu(menu)) = state.overlay.as_ref() else {
        panic!("expected a context menu");
    };
    let labels: Vec<_> = menu
        .items()
        .iter()
        .map(|item| item.label.to_string())
        .collect();
    assert_eq!(labels, ["Cancel job", "Tail log", "Copy job ID"]);

    state.overlay = None;
    let done = row_rect(&state, "101");
    mouse(
        &mut state,
        MouseEventKind::Down(MouseButton::Right),
        (done.x, done.y),
    );
    let Some(ClientShellOverlay::ContextMenu(menu)) = state.overlay.as_ref() else {
        panic!("expected a context menu");
    };
    let labels: Vec<_> = menu
        .items()
        .iter()
        .map(|item| item.label.to_string())
        .collect();
    assert_eq!(labels, ["Copy job ID"]);
}

#[test]
fn copy_job_id_writes_the_row_id_to_the_clipboard() {
    let mut state = state_with(Some(view()));
    let row = row_rect(&state, "100");
    mouse(
        &mut state,
        MouseEventKind::Down(MouseButton::Right),
        (row.x, row.y),
    );
    state.compose(106, 40).unwrap();
    let copy = state.hits.context_menu_rows[2].0;
    let outcome = left_click(&mut state, copy);
    assert!(outcome.actions.iter().any(
        |action| matches!(action, ClientShellAction::ClipboardWrite(bytes) if bytes == b"100")
    ));
}

fn prepare_cancel(state: &mut ClientShellState) -> String {
    let row = row_rect(state, "100");
    mouse(
        state,
        MouseEventKind::Down(MouseButton::Right),
        (row.x, row.y),
    );
    state.compose(106, 40).unwrap();
    let cancel = state.hits.context_menu_rows[0].0;
    let outcome = left_click(state, cancel);
    let methods = endpoint_methods(&outcome);
    assert!(
        matches!(methods.as_slice(), [Method::ListSectionActionPrepare(params)]
            if params.action_id == "cancel" && params.row_id == "100"),
        "{methods:?}"
    );
    let [ClientShellAction::Endpoint { request, .. }] = &outcome.actions[..] else {
        panic!("expected one request");
    };
    request.id.clone()
}

#[test]
fn a_confirmed_action_runs_only_after_enter() {
    let mut state = state_with(Some(view()));
    let id = prepare_cancel(&mut state);
    let (repaint, actions) = state.handle_endpoint_result(
        "boot-1",
        &id,
        Ok(ResponseResult::ListSectionActionPrepared {
            token: "7".into(),
            label: "Cancel job".into(),
            prompt: Some("Cancel job 100 (ued)?".into()),
        }),
    );
    assert!(repaint);
    assert!(actions.is_empty(), "nothing runs before confirmation");
    assert!(matches!(
        state.overlay,
        Some(ClientShellOverlay::ListActionConfirm(_))
    ));
    let text = frame_rows(&state.compose(106, 40).unwrap()).join("\n");
    assert!(text.contains("Cancel job 100 (ued)?"), "{text}");

    let outcome = state.handle_input_bytes(b"\r");
    let methods = endpoint_methods(&outcome);
    assert!(
        matches!(methods.as_slice(), [Method::ListSectionActionRun(params)] if params.token == "7"),
        "{methods:?}"
    );
    assert!(state.overlay.is_none());
}

#[test]
fn escape_cancels_a_confirmation_without_running_anything() {
    let mut state = state_with(Some(view()));
    let id = prepare_cancel(&mut state);
    state.handle_endpoint_result(
        "boot-1",
        &id,
        Ok(ResponseResult::ListSectionActionPrepared {
            token: "7".into(),
            label: "Cancel job".into(),
            prompt: Some("Cancel job 100 (ued)?".into()),
        }),
    );
    let outcome = state.handle_input_bytes(b"\x1b");
    assert!(endpoint_methods(&outcome).is_empty());
    assert!(state.overlay.is_none());
}

#[test]
fn an_action_without_a_prompt_runs_immediately() {
    let mut state = state_with(Some(view()));
    let id = prepare_cancel(&mut state);
    let (_, actions) = state.handle_endpoint_result(
        "boot-1",
        &id,
        Ok(ResponseResult::ListSectionActionPrepared {
            token: "9".into(),
            label: "Tail log".into(),
            prompt: None,
        }),
    );
    assert!(state.overlay.is_none());
    assert!(matches!(
        &actions[..],
        [ClientShellAction::Endpoint { request, .. }]
            if matches!(&request.method, Method::ListSectionActionRun(params) if params.token == "9")
    ));
}

#[test]
fn collapse_state_is_a_persisted_client_preference() {
    let mut state = state_with(Some(view()));
    let header = state.hits.list_section.rect;
    left_click(&mut state, header);
    assert_eq!(state.list_ui.collapsed, Some(true));
}

#[test]
fn wheel_scrolls_the_body_when_rows_overflow() {
    let mut many = view();
    many.groups[0].rows = (0..30)
        .map(|index| ListSectionRow {
            id: format!("{}", 200 + index),
            cells: vec![format!("job{index}"), "0:01:00".into()],
            style: "normal".into(),
            actions: vec![],
        })
        .collect();
    many.max_visible_rows = 6;
    let mut state = state_with(Some(many));
    let body = state.hits.list_section.body;
    assert!(state.hits.list_section.max_scroll > 0);
    mouse(&mut state, MouseEventKind::ScrollDown, (body.x, body.y));
    assert_eq!(state.list_ui.scroll, 1);
    mouse(&mut state, MouseEventKind::ScrollUp, (body.x, body.y));
    assert_eq!(state.list_ui.scroll, 0);
}
