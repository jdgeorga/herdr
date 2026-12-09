//! Client-rendered list section (SLURM jobs in this fork).
//!
//! The server polls the provider and publishes rows through the
//! `endpoint.list-section.v1` projection. This module owns everything the
//! client does with them: the bottom-of-sidebar carve, rendering, and the
//! presentation state (collapsed, selection, scroll) that never leaves the
//! client.
//!
//! Geometry is computed once per frame: [`carve`] decides the rects, and
//! [`render`] draws into exactly those rects while recording the hit targets
//! mouse handling reads, so a click maps to the row the renderer drew.

use super::render::{display_width, put_segment, put_text};
use super::*;
use crate::protocol::endpoint::{
    ListSectionAlign, ListSectionColumn, ListSectionGroup, ListSectionRow, ListSectionView,
};
use crate::ui::truncate_end;

/// Spaces and Agents each keep at least this many rows when the section is
/// carved out of the sidebar.
const MIN_SECTION_ROWS: u16 = 3;

/// Client-local presentation state for the list section.
#[derive(Debug, Default)]
pub(in crate::client::shell) struct ListSectionUi {
    /// `None` follows the server's `collapsed_default`.
    pub(in crate::client::shell) collapsed: Option<bool>,
    pub(in crate::client::shell) collapsed_groups: HashSet<String>,
    pub(in crate::client::shell) selected_row: Option<String>,
    /// Index of the first visible body row (group headers and rows alike).
    pub(in crate::client::shell) scroll: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::client::shell) enum ListRowKind {
    Group,
    Row,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::client::shell) struct ListRowHit {
    pub(in crate::client::shell) rect: Rect,
    pub(in crate::client::shell) row_id: String,
    pub(in crate::client::shell) group_id: String,
    pub(in crate::client::shell) kind: ListRowKind,
}

/// Hit targets recorded by [`render`].
#[derive(Clone, Debug, Default)]
pub(in crate::client::shell) struct ListSectionHits {
    pub(in crate::client::shell) rect: Rect,
    pub(in crate::client::shell) chevron: Rect,
    pub(in crate::client::shell) mode_toggle: Rect,
    pub(in crate::client::shell) body: Rect,
    pub(in crate::client::shell) rows: Vec<ListRowHit>,
    pub(in crate::client::shell) scrollbar: Rect,
    pub(in crate::client::shell) scroll_metrics: Option<crate::pane::ScrollMetrics>,
    pub(in crate::client::shell) max_scroll: usize,
}

/// One line of the section body, independent of scroll position.
enum PlanRow<'a> {
    Group {
        group: &'a ListSectionGroup,
        collapsed: bool,
    },
    Row {
        group_id: &'a str,
        row: &'a ListSectionRow,
    },
}

/// The rects [`carve`] decided on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::client::shell) struct ListSectionCarve {
    /// Where the section draws (border column already excluded).
    pub(in crate::client::shell) rect: Rect,
    /// What remains for Spaces and Agents, same width as the input area.
    pub(in crate::client::shell) sections: Rect,
    /// Only the header fits: draw the collapsed-style header.
    pub(in crate::client::shell) header_only: bool,
}

pub(in crate::client::shell) fn is_collapsed(view: &ListSectionView, ui: &ListSectionUi) -> bool {
    ui.collapsed.unwrap_or(view.collapsed_default)
}

/// Whether the section has anything to show yet. A provider that fails on its
/// very first poll still shows a header with the error rather than staying
/// invisible; an enabled-but-never-polled section stays hidden.
pub(in crate::client::shell) fn has_content(view: &ListSectionView) -> bool {
    view.title.is_some()
        || view.summary.is_some()
        || !view.groups.is_empty()
        || view.stale
        || view.last_error.is_some()
}

fn body_plan<'a>(view: &'a ListSectionView, ui: &ListSectionUi) -> Vec<PlanRow<'a>> {
    let mut plan = Vec::new();
    for group in &view.groups {
        let collapsed = ui.collapsed_groups.contains(&group.id);
        plan.push(PlanRow::Group { group, collapsed });
        if !collapsed {
            for row in &group.rows {
                plan.push(PlanRow::Row {
                    group_id: &group.id,
                    row,
                });
            }
        }
    }
    plan
}

/// Rows the section wants: its header plus, unless collapsed, every group
/// header and job row. `max_visible_rows` bounds this total.
fn content_rows(view: &ListSectionView, ui: &ListSectionUi) -> u16 {
    if is_collapsed(view, ui) {
        return 1;
    }
    (1 + body_plan(view, ui).len()).min(usize::from(u16::MAX)) as u16
}

/// Carves the section off the bottom of `area` (above the toggle row), or
/// returns `None` when the section is absent, empty, or there is no room.
///
/// With `H` rows above the toggle and Spaces and Agents needing three rows
/// each: `H - 6 >= wanted` gives the section `wanted` rows, `1 <= H - 6 <
/// wanted` gives it the remainder with a scrollbar (a single row is the
/// header alone), and `H < 7` hides it so the sidebar falls back to the
/// two-section layout.
pub(in crate::client::shell) fn carve(
    view: Option<&ListSectionView>,
    ui: &ListSectionUi,
    area: Rect,
) -> Option<ListSectionCarve> {
    let view = view.filter(|view| has_content(view))?;
    if area.width < 2 || area.height == 0 {
        return None;
    }
    let wanted = content_rows(view, ui).min(view.max_visible_rows.max(1));
    let usable = area.height.saturating_sub(1);
    let reserved = MIN_SECTION_ROWS * 2;
    if usable < reserved + 1 {
        return None;
    }
    let rows = if usable >= wanted.saturating_add(reserved) {
        wanted
    } else {
        usable - reserved
    };
    // One row is only room for the header: draw it collapsed-style.
    let header_only = rows <= 1;
    let sections_height = usable - rows;
    let sections = Rect::new(area.x, area.y, area.width, sections_height);
    let rect = Rect::new(
        area.x,
        area.y + sections_height,
        area.width.saturating_sub(1),
        rows,
    );
    Some(ListSectionCarve {
        rect,
        sections,
        header_only,
    })
}

fn scroll_metrics(
    total_rows: usize,
    body_height: u16,
    scroll: usize,
) -> (usize, crate::pane::ScrollMetrics) {
    let body_height = usize::from(body_height);
    let max_scroll = total_rows.saturating_sub(body_height);
    let scroll = scroll.min(max_scroll);
    let viewport_rows = total_rows.saturating_sub(scroll).min(body_height);
    (
        scroll,
        crate::pane::ScrollMetrics {
            offset_from_bottom: max_scroll - scroll,
            max_offset_from_bottom: max_scroll,
            viewport_rows,
        },
    )
}

fn stale_label(view: &ListSectionView) -> Option<String> {
    if !view.stale {
        return None;
    }
    Some(match &view.last_success_label {
        Some(label) => format!("stale · {label}"),
        None => "stale".to_string(),
    })
}

fn mode_toggle_text(view: &ListSectionView) -> String {
    format!("[{}]", view.modes.join("|"))
}

/// Text on the right of the header, and whether it is the mode toggle (the
/// only part with a hit target). Staleness wins: there is no room for both,
/// and a stale result is the more actionable state.
fn header_right(view: &ListSectionView, header_only: bool) -> Option<(String, bool)> {
    if let Some(stale) = stale_label(view) {
        return Some((stale, false));
    }
    if header_only || view.modes.len() < 2 {
        return None;
    }
    Some((mode_toggle_text(view), true))
}

fn style_for(view: &ListSectionView, name: &str, palette: &Palette) -> Style {
    let color = view
        .styles
        .get(name)
        .or_else(|| view.styles.get("normal"))
        .map(|value| crate::config::parse_color(value))
        .unwrap_or(palette.text);
    Style::default().fg(color)
}

/// Splits `row` into one rect per column: fixed columns take their width,
/// fill columns share what is left, and one cell separates neighbours.
fn column_rects(row: Rect, columns: &[ListSectionColumn]) -> Vec<Rect> {
    if columns.is_empty() || row.width == 0 {
        return Vec::new();
    }
    let gaps = (columns.len() - 1) as u16;
    let fixed_total: u16 = columns.iter().filter_map(|column| column.width).sum();
    let fill_count = columns
        .iter()
        .filter(|column| column.width.is_none())
        .count() as u16;
    let mut fill_budget = row.width.saturating_sub(fixed_total).saturating_sub(gaps);
    let mut fill_remaining = fill_count;

    let right_edge = row.x + row.width;
    let mut x = row.x;
    let mut rects = Vec::with_capacity(columns.len());
    for (index, column) in columns.iter().enumerate() {
        if index > 0 {
            x = x.saturating_add(1).min(right_edge);
        }
        let width = match column.width {
            Some(width) => width,
            None if fill_remaining > 0 => {
                let share = fill_budget / fill_remaining;
                fill_budget -= share;
                fill_remaining -= 1;
                share
            }
            None => 0,
        };
        let width = width.min(right_edge.saturating_sub(x));
        rects.push(Rect::new(x, row.y, width, 1));
        x = x.saturating_add(width);
    }
    rects
}

fn render_header(
    buffer: &mut Buffer,
    rect: Rect,
    view: &ListSectionView,
    header_only: bool,
    collapsed_style: bool,
    palette: &Palette,
    hits: &mut ListSectionHits,
) {
    hits.chevron = Rect::new(rect.x, rect.y, 1.min(rect.width), 1);
    put_text(
        buffer,
        rect.x,
        rect.y,
        1,
        if collapsed_style { "▸" } else { "▾" },
        Style::default().fg(palette.accent),
    );

    let right = header_right(view, header_only);
    let right_width = right
        .as_ref()
        .map_or(0, |(text, _)| display_width(text).min(rect.width));
    let gap = u16::from(right.is_some());
    let left_x = rect.x.saturating_add(2);
    let left_width = rect
        .width
        .saturating_sub(2)
        .saturating_sub(right_width)
        .saturating_sub(gap);

    let mut left = view.title.as_deref().unwrap_or("JOBS").to_string();
    if collapsed_style {
        if let Some(summary) = view
            .summary
            .as_deref()
            .filter(|summary| !summary.is_empty())
        {
            left = format!("{left}  {summary}");
        }
    }
    put_text(
        buffer,
        left_x,
        rect.y,
        left_width,
        &truncate_end(&left, usize::from(left_width)),
        Style::default()
            .fg(palette.overlay0)
            .add_modifier(Modifier::BOLD),
    );

    let Some((text, is_toggle)) = right else {
        return;
    };
    let width = display_width(&text).min(rect.width);
    let x = rect.x + rect.width.saturating_sub(width);
    if !is_toggle {
        put_text(
            buffer,
            x,
            rect.y,
            width,
            &text,
            Style::default().fg(palette.peach),
        );
        return;
    }
    hits.mode_toggle = Rect::new(x, rect.y, width, 1);
    let dim = Style::default().fg(palette.overlay0);
    let end = x + width;
    let mut cursor = put_segment(buffer, x, rect.y, end, "[", dim);
    for (index, mode) in view.modes.iter().enumerate() {
        if index > 0 {
            cursor = put_segment(buffer, cursor, rect.y, end, "|", dim);
        }
        let style = if *mode == view.mode {
            Style::default()
                .fg(palette.text)
                .add_modifier(Modifier::BOLD)
        } else {
            dim.add_modifier(Modifier::DIM)
        };
        cursor = put_segment(buffer, cursor, rect.y, end, mode, style);
    }
    put_segment(buffer, cursor, rect.y, end, "]", dim);
}

fn render_group_header(
    buffer: &mut Buffer,
    rect: Rect,
    group: &ListSectionGroup,
    collapsed: bool,
    palette: &Palette,
) {
    if rect.width == 0 {
        return;
    }
    put_text(
        buffer,
        rect.x,
        rect.y,
        rect.width.min(2),
        if collapsed { "▸ " } else { "▾ " },
        Style::default().fg(palette.accent),
    );
    let label_width = rect.width.saturating_sub(2);
    put_text(
        buffer,
        rect.x.saturating_add(2),
        rect.y,
        label_width,
        &truncate_end(&group.label, usize::from(label_width)),
        Style::default()
            .fg(palette.overlay1)
            .add_modifier(Modifier::BOLD),
    );
}

fn render_row(
    buffer: &mut Buffer,
    rect: Rect,
    row: &ListSectionRow,
    view: &ListSectionView,
    selected: bool,
    palette: &Palette,
) {
    if rect.width == 0 {
        return;
    }
    if selected {
        buffer.set_style(rect, Style::default().bg(palette.surface0));
    }
    let style = style_for(view, &row.style, palette);
    let background = if selected {
        style.bg(palette.surface0)
    } else {
        style
    };
    for (index, column_rect) in column_rects(rect, &view.columns).iter().enumerate() {
        if column_rect.width == 0 {
            continue;
        }
        let text = truncate_end(
            row.cells.get(index).map_or("", String::as_str),
            usize::from(column_rect.width),
        );
        let x = match view.columns[index].align {
            ListSectionAlign::Right => {
                let width = display_width(&text).min(column_rect.width);
                column_rect.x + column_rect.width - width
            }
            ListSectionAlign::Left | ListSectionAlign::Unknown => column_rect.x,
        };
        put_text(
            buffer,
            x,
            column_rect.y,
            column_rect.width,
            &text,
            background,
        );
    }
}

/// Draws the section into `carve.rect` and records its hit targets. Clamps
/// `ui.scroll` and drops a selection whose row vanished.
pub(in crate::client::shell) fn render(
    buffer: &mut Buffer,
    carve: &ListSectionCarve,
    view: &ListSectionView,
    ui: &mut ListSectionUi,
    palette: &Palette,
    hits: &mut ListSectionHits,
) {
    let rect = carve.rect;
    *hits = ListSectionHits {
        rect,
        ..ListSectionHits::default()
    };
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    if ui.selected_row.as_ref().is_some_and(|selected| {
        !view
            .groups
            .iter()
            .any(|group| group.rows.iter().any(|row| &row.id == selected))
    }) {
        ui.selected_row = None;
    }
    let collapsed_style = is_collapsed(view, ui) || rect.height <= 1;
    let header = Rect::new(rect.x, rect.y, rect.width, 1);
    render_header(
        buffer,
        header,
        view,
        carve.header_only,
        collapsed_style,
        palette,
        hits,
    );
    if rect.height <= 1 {
        return;
    }

    let body = Rect::new(rect.x, rect.y + 1, rect.width, rect.height - 1);
    let plan = body_plan(view, ui);
    let (scroll, metrics) = scroll_metrics(plan.len(), body.height, ui.scroll);
    ui.scroll = scroll;
    let has_scrollbar = crate::ui::should_show_scrollbar(metrics) && body.width > 1;
    let content_width = body.width.saturating_sub(u16::from(has_scrollbar));
    hits.body = body;
    hits.max_scroll = metrics.max_offset_from_bottom;
    hits.scroll_metrics = Some(metrics);

    for (offset, plan_row) in plan
        .iter()
        .skip(scroll)
        .take(metrics.viewport_rows)
        .enumerate()
    {
        let row_rect = Rect::new(body.x, body.y + offset as u16, content_width, 1);
        match plan_row {
            PlanRow::Group { group, collapsed } => {
                render_group_header(buffer, row_rect, group, *collapsed, palette);
                hits.rows.push(ListRowHit {
                    rect: row_rect,
                    row_id: group.id.clone(),
                    group_id: group.id.clone(),
                    kind: ListRowKind::Group,
                });
            }
            PlanRow::Row { group_id, row } => {
                let selected = ui.selected_row.as_deref() == Some(row.id.as_str());
                render_row(buffer, row_rect, row, view, selected, palette);
                hits.rows.push(ListRowHit {
                    rect: row_rect,
                    row_id: row.id.clone(),
                    group_id: (*group_id).to_string(),
                    kind: ListRowKind::Row,
                });
            }
        }
    }
    if has_scrollbar {
        let track = Rect::new(
            body.x + body.width.saturating_sub(1),
            body.y,
            1,
            body.height,
        );
        hits.scrollbar = track;
        super::scroll::render_list_scrollbar(buffer, track, metrics, palette);
    }
}

/// The row with `row_id`, wherever it sits.
pub(in crate::client::shell) fn find_row<'a>(
    view: &'a ListSectionView,
    row_id: &str,
) -> Option<&'a ListSectionRow> {
    view.groups
        .iter()
        .flat_map(|group| &group.rows)
        .find(|row| row.id == row_id)
}

impl ClientShellState {
    /// Left click inside the section. Returns whether the click was consumed.
    ///
    /// Header: the mode toggle cycles `ui.sidebar.list.modes` (the server
    /// polls again at once); anywhere else on the header collapses or expands
    /// the section, remembered across restarts. Group header: collapses that
    /// group. Job row: selects it (selection is visual only).
    pub(super) fn handle_list_section_left_click(
        &mut self,
        mouse: crossterm::event::MouseEvent,
        outcome: &mut ClientShellInput,
    ) -> bool {
        let point = (mouse.column, mouse.row);
        let hits = &self.hits.list_section;
        if !super::contains(hits.rect, point) {
            return false;
        }
        if super::contains(hits.scrollbar, point) {
            if let Some(metrics) = hits.scroll_metrics {
                if let Some(grab_row_offset) =
                    crate::ui::scrollbar_thumb_grab_offset(metrics, hits.scrollbar, mouse.row)
                {
                    self.chrome_drag = Some(ClientChromeDrag::ListScrollbar { grab_row_offset });
                } else {
                    let offset =
                        crate::ui::scrollbar_offset_from_row(metrics, hits.scrollbar, mouse.row);
                    self.set_list_scroll(metrics.max_offset_from_bottom.saturating_sub(offset));
                    outcome.repaint = true;
                }
            }
            return true;
        }
        if super::contains(hits.mode_toggle, point) {
            self.cycle_list_mode(outcome);
            return true;
        }
        if mouse.row == hits.rect.y {
            self.toggle_list_collapsed(outcome);
            return true;
        }
        let Some(hit) = hits
            .rows
            .iter()
            .find(|hit| super::contains(hit.rect, point))
            .cloned()
        else {
            return true;
        };
        match hit.kind {
            ListRowKind::Group => {
                if !self.list_ui.collapsed_groups.remove(&hit.group_id) {
                    self.list_ui.collapsed_groups.insert(hit.group_id);
                }
            }
            ListRowKind::Row => self.list_ui.selected_row = Some(hit.row_id),
        }
        outcome.repaint = true;
        true
    }

    /// Right click on a job row opens its action menu. Returns whether the
    /// click landed in the section (so no pane or workspace menu opens).
    pub(super) fn handle_list_section_right_click(
        &mut self,
        mouse: crossterm::event::MouseEvent,
        outcome: &mut ClientShellInput,
    ) -> bool {
        let point = (mouse.column, mouse.row);
        if !super::contains(self.hits.list_section.rect, point) {
            return false;
        }
        let Some(hit) = self
            .hits
            .list_section
            .rows
            .iter()
            .find(|hit| hit.kind == ListRowKind::Row && super::contains(hit.rect, point))
            .cloned()
        else {
            return true;
        };
        let Some(view) = self.active_list_section() else {
            return true;
        };
        let Some(row) = find_row(view, &hit.row_id) else {
            return true;
        };
        // The row's `actions` authorize; the configured actions supply the
        // labels and menu order. The server re-checks both when it prepares.
        let actions = view
            .actions
            .iter()
            .filter(|action| row.actions.contains(&action.id))
            .map(|action| (action.id.clone(), action.label.clone()))
            .collect();
        self.list_ui.selected_row = Some(hit.row_id.clone());
        self.overlay = Some(ClientShellOverlay::ContextMenu(ClientContextMenuOverlay {
            target: ClientContextMenuTarget::ListRow {
                row_id: hit.row_id,
                actions,
            },
            x: mouse.column,
            y: mouse.row,
            highlighted: 0,
        }));
        outcome.repaint = true;
        true
    }

    /// Wheel inside the section scrolls its body. Returns whether it did.
    pub(super) fn handle_list_section_wheel(
        &mut self,
        point: (u16, u16),
        up: bool,
        outcome: &mut ClientShellInput,
    ) -> bool {
        if !super::contains(self.hits.list_section.rect, point) {
            return false;
        }
        let max = self.hits.list_section.max_scroll;
        let next = if up {
            self.list_ui.scroll.saturating_sub(1)
        } else {
            self.list_ui.scroll.saturating_add(1).min(max)
        };
        if next != self.list_ui.scroll {
            self.list_ui.scroll = next;
            outcome.repaint = true;
        }
        true
    }

    pub(super) fn set_list_scroll(&mut self, scroll: usize) {
        self.list_ui.scroll = scroll.min(self.hits.list_section.max_scroll);
    }

    pub(super) fn drag_list_scrollbar(&mut self, row: u16, grab_row_offset: u16) -> bool {
        let Some(metrics) = self.hits.list_section.scroll_metrics else {
            return false;
        };
        let offset = crate::ui::scrollbar_offset_from_drag_row(
            metrics,
            self.hits.list_section.scrollbar,
            row,
            grab_row_offset,
        );
        let next = metrics.max_offset_from_bottom.saturating_sub(offset);
        let changed = next != self.list_ui.scroll;
        self.list_ui.scroll = next;
        changed
    }

    fn toggle_list_collapsed(&mut self, outcome: &mut ClientShellInput) {
        let Some(view) = self.active_list_section() else {
            return;
        };
        let collapsed = is_collapsed(view, &self.list_ui);
        self.list_ui.collapsed = Some(!collapsed);
        self.list_ui.scroll = 0;
        outcome.repaint = true;
        self.persist_chrome_preferences(outcome);
    }

    fn cycle_list_mode(&mut self, outcome: &mut ClientShellInput) {
        let Some(view) = self.active_list_section() else {
            return;
        };
        if view.modes.is_empty() {
            return;
        }
        let next = view
            .modes
            .iter()
            .position(|mode| *mode == view.mode)
            .map_or(0, |index| (index + 1) % view.modes.len());
        let mode = view.modes[next].clone();
        self.list_ui.scroll = 0;
        self.push_endpoint_method(
            crate::api::schema::Method::ListSectionModeSet(
                crate::api::schema::ListSectionModeSetParams { mode },
            ),
            outcome,
        );
        outcome.repaint = true;
    }

    /// Asks the server to resolve and freeze `action_id` for `row_id`. The
    /// reply opens the confirmation or runs the action.
    pub(super) fn request_list_action(
        &mut self,
        action_id: String,
        row_id: String,
        outcome: &mut ClientShellInput,
    ) {
        self.push_endpoint_method_with_kind(
            crate::api::schema::Method::ListSectionActionPrepare(
                crate::api::schema::ListSectionActionPrepareParams { action_id, row_id },
            ),
            PendingEndpointKind::ListActionPrepare,
            outcome,
        );
    }

    /// Handles a successful `list_section.action.prepare` reply.
    pub(super) fn complete_list_action_prepare(
        &mut self,
        result: Result<crate::api::schema::ResponseResult, ClientShellEndpointError>,
    ) -> (bool, Vec<ClientShellAction>) {
        match result {
            Ok(crate::api::schema::ResponseResult::ListSectionActionPrepared {
                token,
                label,
                prompt,
            }) => match prompt {
                Some(detail) => {
                    self.overlay = Some(ClientShellOverlay::ListActionConfirm(
                        ClientListActionConfirmOverlay {
                            token,
                            title: label,
                            detail,
                        },
                    ));
                    (true, Vec::new())
                }
                None => {
                    let mut outcome = ClientShellInput::default();
                    self.run_list_action(token, &mut outcome);
                    (true, outcome.actions)
                }
            },
            Ok(_) => {
                self.set_endpoint_error("endpoint returned an unexpected list action result");
                (true, Vec::new())
            }
            Err(_) => (true, Vec::new()),
        }
    }

    pub(super) fn run_list_action(&mut self, token: String, outcome: &mut ClientShellInput) {
        self.push_endpoint_method(
            crate::api::schema::Method::ListSectionActionRun(
                crate::api::schema::ListSectionActionRunParams { token },
            ),
            outcome,
        );
    }

    /// Enter on the confirmation: run the action the server froze.
    pub(super) fn accept_list_action_confirmation(&mut self, outcome: &mut ClientShellInput) {
        let Some(ClientShellOverlay::ListActionConfirm(confirm)) = self.overlay.take() else {
            return;
        };
        outcome.repaint = true;
        self.run_list_action(confirm.token, outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::endpoint::ListSectionActionView;

    pub(in crate::client::shell) fn sample_view() -> ListSectionView {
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
                    width: Some(3),
                    align: ListSectionAlign::Right,
                },
                ListSectionColumn {
                    width: Some(7),
                    align: ListSectionAlign::Right,
                },
            ],
            styles: [
                ("normal".to_string(), "#ebdbb2".to_string()),
                ("ok".to_string(), "#b8bb26".to_string()),
            ]
            .into_iter()
            .collect(),
            stale: false,
            last_success_label: None,
            last_error: None,
            groups: vec![
                ListSectionGroup {
                    id: "running".into(),
                    label: "Running".into(),
                    rows: vec![
                        ListSectionRow {
                            id: "100".into(),
                            cells: vec!["ued".into(), "4N".into(), "1:23:45".into()],
                            style: "normal".into(),
                            actions: vec!["cancel".into(), "tail".into()],
                        },
                        ListSectionRow {
                            id: "101".into(),
                            cells: vec!["relax".into(), "1N".into(), "0:10:00".into()],
                            style: "ok".into(),
                            actions: vec![],
                        },
                    ],
                },
                ListSectionGroup {
                    id: "queued".into(),
                    label: "Queued".into(),
                    rows: vec![ListSectionRow {
                        id: "102".into(),
                        cells: vec!["wannier".into(), "2N".into(), "4:00:00".into()],
                        style: "normal".into(),
                        actions: vec!["cancel".into()],
                    }],
                },
            ],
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

    fn palette() -> Palette {
        crate::app::state::Palette::catppuccin()
    }

    #[test]
    fn carve_hides_the_section_when_the_sidebar_is_too_short() {
        let view = sample_view();
        let ui = ListSectionUi::default();
        // H = height - 1 (toggle row); the section needs H >= 7.
        assert!(carve(Some(&view), &ui, Rect::new(0, 0, 24, 7)).is_none());
        assert!(carve(Some(&view), &ui, Rect::new(0, 0, 24, 8)).is_some());
    }

    #[test]
    fn carve_follows_the_degradation_table() {
        let view = sample_view(); // wants 1 header + 2 groups + 3 rows = 6
        let ui = ListSectionUi::default();
        // usable = 31: plenty of room, gets exactly what it wants.
        let carved = carve(Some(&view), &ui, Rect::new(0, 0, 24, 32)).unwrap();
        assert_eq!(carved.rect.height, 6);
        assert!(!carved.header_only);
        // usable = 10: Spaces and Agents keep 6, the section gets 4.
        let carved = carve(Some(&view), &ui, Rect::new(0, 0, 24, 11)).unwrap();
        assert_eq!(carved.rect.height, 4);
        assert!(!carved.header_only);
        // usable = 7: only the header row fits.
        let carved = carve(Some(&view), &ui, Rect::new(0, 0, 24, 8)).unwrap();
        assert_eq!(carved.rect.height, 1);
        assert!(carved.header_only);
    }

    #[test]
    fn carve_leaves_the_toggle_row_and_the_border_column() {
        let view = sample_view();
        let ui = ListSectionUi::default();
        let area = Rect::new(0, 0, 24, 32);
        let carved = carve(Some(&view), &ui, area).unwrap();
        assert_eq!(carved.rect.width, area.width - 1);
        assert_eq!(carved.sections.width, area.width);
        // sections + section + toggle row tile the area exactly.
        assert_eq!(carved.sections.height + carved.rect.height + 1, area.height);
        assert_eq!(carved.rect.y, carved.sections.bottom());
        assert!(carved.rect.bottom() < area.bottom());
    }

    #[test]
    fn collapsed_section_wants_one_row_and_max_visible_rows_bounds_the_rest() {
        let mut view = sample_view();
        let mut ui = ListSectionUi::default();
        view.max_visible_rows = 4;
        assert_eq!(
            carve(Some(&view), &ui, Rect::new(0, 0, 24, 40))
                .unwrap()
                .rect
                .height,
            4
        );
        ui.collapsed = Some(true);
        assert_eq!(
            carve(Some(&view), &ui, Rect::new(0, 0, 24, 40))
                .unwrap()
                .rect
                .height,
            1
        );
    }

    #[test]
    fn a_never_polled_section_stays_hidden_but_a_failed_one_shows() {
        let mut view = sample_view();
        view.title = None;
        view.summary = None;
        view.groups.clear();
        let ui = ListSectionUi::default();
        assert!(carve(Some(&view), &ui, Rect::new(0, 0, 24, 32)).is_none());
        view.stale = true;
        view.last_error = Some("boom".into());
        assert!(carve(Some(&view), &ui, Rect::new(0, 0, 24, 32)).is_some());
    }

    #[test]
    fn render_records_exactly_the_rects_it_draws_into() {
        let view = sample_view();
        let mut ui = ListSectionUi::default();
        let area = Rect::new(0, 0, 24, 32);
        let carved = carve(Some(&view), &ui, area).unwrap();
        let mut buffer = Buffer::empty(area);
        let mut hits = ListSectionHits::default();
        render(&mut buffer, &carved, &view, &mut ui, &palette(), &mut hits);

        assert_eq!(hits.rect, carved.rect);
        // 2 group headers + 3 job rows, one line each, below the header.
        assert_eq!(hits.rows.len(), 5);
        for (index, hit) in hits.rows.iter().enumerate() {
            assert_eq!(hit.rect.y, carved.rect.y + 1 + index as u16);
            assert_eq!(hit.rect.x, carved.rect.x);
        }
        assert_eq!(hits.rows[0].kind, ListRowKind::Group);
        assert_eq!(hits.rows[1].row_id, "100");
        assert_eq!(hits.rows[1].group_id, "running");
        assert_eq!(hits.rows[4].row_id, "102");

        // The first row's cells land in its recorded rect.
        let row_text: String = (hits.rows[1].rect.x..hits.rows[1].rect.right())
            .map(|x| buffer[(x, hits.rows[1].rect.y)].symbol().to_string())
            .collect();
        assert!(row_text.starts_with("ued"), "{row_text:?}");
        assert!(row_text.contains("1:23:45"), "{row_text:?}");
        // The mode toggle is recorded on the header row.
        assert_eq!(hits.mode_toggle.y, carved.rect.y);
        assert!(hits.mode_toggle.width > 0);
        assert!(hits.scrollbar.is_empty());
    }

    #[test]
    fn scrolling_clamps_and_a_scrollbar_appears_when_rows_overflow() {
        let view = sample_view();
        let mut ui = ListSectionUi {
            scroll: 99,
            ..ListSectionUi::default()
        };
        let area = Rect::new(0, 0, 24, 11); // section gets 4 rows: header + 3 body
        let carved = carve(Some(&view), &ui, area).unwrap();
        let mut buffer = Buffer::empty(area);
        let mut hits = ListSectionHits::default();
        render(&mut buffer, &carved, &view, &mut ui, &palette(), &mut hits);
        // 5 body rows in a 3-row viewport: max scroll is 2.
        assert_eq!(ui.scroll, 2);
        assert_eq!(hits.max_scroll, 2);
        assert_eq!(hits.rows.len(), 3);
        assert!(!hits.scrollbar.is_empty());
        assert_eq!(hits.rows[0].row_id, "101");
    }

    #[test]
    fn a_vanished_selection_is_cleared_and_a_surviving_one_is_kept() {
        let view = sample_view();
        let area = Rect::new(0, 0, 24, 32);
        for (selected, kept) in [("100", true), ("gone", false)] {
            let mut ui = ListSectionUi {
                selected_row: Some(selected.to_string()),
                ..ListSectionUi::default()
            };
            let carved = carve(Some(&view), &ui, area).unwrap();
            let mut buffer = Buffer::empty(area);
            let mut hits = ListSectionHits::default();
            render(&mut buffer, &carved, &view, &mut ui, &palette(), &mut hits);
            assert_eq!(ui.selected_row.is_some(), kept, "selected {selected}");
        }
    }

    #[test]
    fn collapsed_groups_hide_their_rows_but_keep_the_group_header() {
        let view = sample_view();
        let mut ui = ListSectionUi::default();
        ui.collapsed_groups.insert("running".into());
        let area = Rect::new(0, 0, 24, 32);
        let carved = carve(Some(&view), &ui, area).unwrap();
        assert_eq!(carved.rect.height, 1 + 2 + 1);
        let mut buffer = Buffer::empty(area);
        let mut hits = ListSectionHits::default();
        render(&mut buffer, &carved, &view, &mut ui, &palette(), &mut hits);
        let ids: Vec<_> = hits.rows.iter().map(|hit| hit.row_id.as_str()).collect();
        assert_eq!(ids, ["running", "queued", "102"]);
    }

    #[test]
    fn column_rects_share_fill_width_and_separate_columns() {
        let columns = vec![
            ListSectionColumn {
                width: None,
                align: ListSectionAlign::Left,
            },
            ListSectionColumn {
                width: Some(3),
                align: ListSectionAlign::Right,
            },
            ListSectionColumn {
                width: Some(7),
                align: ListSectionAlign::Right,
            },
        ];
        let rects = column_rects(Rect::new(2, 5, 23, 1), &columns);
        assert_eq!(rects.len(), 3);
        // 23 wide - 3 - 7 - 2 gaps = 11 for the fill column.
        assert_eq!(rects[0], Rect::new(2, 5, 11, 1));
        assert_eq!(rects[1], Rect::new(14, 5, 3, 1));
        assert_eq!(rects[2], Rect::new(18, 5, 7, 1));
    }
}
