//! The row detail sidebar: the selected row of the active query tab's
//! results as a vertical form, one field per column, along the right side of
//! the window.
//!
//! Fields edit through the grid's own pending edit path, so a change shows in
//! the grid, in the pending SQL and in Commit exactly as a cell edit does.
//! Binding goes both ways without echoing: a field applies its text as it is
//! typed, but only while it has focus, so the text the panel itself puts into
//! a field never reads as an edit. The grid's changes refill every field but
//! the focused one, which already says what the grid now holds. Fields are
//! refilled in place rather than rebuilt, so clicking from one field into the
//! next keeps that focus.

use gpui::{
    App, AppContext as _, Context, Entity, EntityId, FocusHandle, Focusable as _,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Editor, EditorState, InputEvent, RopeExt as _, Textarea, TextareaState},
    popover::Popover,
    v_flex,
};

use blanco_core::connection_trait::ColumnType;
use blanco_ui::IconName;
use blanco_ui::table::TableSelection;

use super::ResultsPanel;
use super::date_time_picker::{DateTimePicker, DateTimePickerEvent};
use super::json_text::{format_json, is_json_document, minify_json};
use super::results_table_delegate::results_settings;
use super::temporal::{TemporalShape, TemporalValue};
use crate::app::{RowDetailNextRow, RowDetailPreviousRow, ToggleCellExpression};
use crate::editor::EditorPanel;

/// Key context of the panel, which scopes its next and previous row shortcuts.
pub const ROW_DETAIL_CONTEXT: &str = "RowDetail";

/// Starting width of the sidebar, before the user drags its divider.
pub const ROW_DETAIL_WIDTH: f32 = 360.;

pub struct RowDetailPanel {
    editor_panel: WeakEntity<EditorPanel>,
    open: bool,
    /// The results panel the fields were filled from, the active query
    /// tab's when they were.
    results: Option<WeakEntity<ResultsPanel>>,
    /// The result table the fields were filled from. Switching result tabs
    /// swaps the table, which refills the panel.
    table_id: Option<EntityId>,
    /// The table `_results_subscriptions` observe.
    observed_table: Option<EntityId>,
    /// The row shown, an index into the grid's rows.
    row: Option<usize>,
    fields: Vec<DetailField>,
    /// The date and time picker open on a field, by column.
    date_picker: Option<OpenDatePicker>,
    scroll_handle: ScrollHandle,
    _editor_subscription: Option<Subscription>,
    /// Observations of `results` and of its table.
    _results_subscriptions: Vec<Subscription>,
}

struct DetailField {
    name: SharedString,
    data_type: SharedString,
    column_type: Option<ColumnType>,
    is_json: bool,
    /// The cell holds a preview of a deferred value. The field stays read
    /// only until the full value is in the grid, or editing it would store
    /// the preview.
    deferred: bool,
    input: FieldInput,
    /// The cell's value when the field was last filled. A field whose text
    /// still matches it has no change of its own to apply.
    synced: Option<String>,
    /// What a date or time cell holds, for its picker.
    temporal: Option<TemporalShape>,
    /// The field's text is SQL for the server to evaluate rather than a
    /// value, as the grid's SQL toggle makes it.
    as_expression: bool,
    /// Whether the cell was an expression when the field was last filled.
    /// Toggling the field away from it is a change to apply even when the
    /// text is not.
    synced_expression: bool,
    _subscription: Subscription,
}

struct OpenDatePicker {
    col: usize,
    picker: Entity<DateTimePicker>,
    _subscription: Subscription,
}

/// A field's input: plain text, or a code editor for JSON.
#[derive(Clone)]
pub(crate) enum FieldInput {
    Text(Entity<TextareaState>),
    Json(Entity<EditorState>),
}

impl FieldInput {
    pub(crate) fn value(&self, cx: &App) -> String {
        match self {
            Self::Text(input) => input.read(cx).value().to_string(),
            Self::Json(input) => input.read(cx).value().to_string(),
        }
    }

    pub(crate) fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self {
            Self::Text(input) => input.focus_handle(cx),
            Self::Json(input) => input.focus_handle(cx),
        }
    }

    fn is_json(&self) -> bool {
        matches!(self, Self::Json(_))
    }

    fn set_value(&self, text: String, null: bool, window: &mut Window, cx: &mut App) {
        let placeholder = if null { "NULL" } else { "" };
        match self {
            Self::Text(input) => input.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx);
                input.set_value(text, window, cx);
            }),
            Self::Json(input) => input.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx);
                input.set_value(text, window, cx);
            }),
        }
    }
}

/// What the panel should show: the active query tab's results, its table,
/// and the row in it.
struct Target {
    results: Entity<ResultsPanel>,
    table_id: EntityId,
    row: Option<usize>,
}

impl RowDetailPanel {
    pub fn new(editor_panel: &Entity<EditorPanel>) -> Self {
        Self {
            editor_panel: editor_panel.downgrade(),
            open: false,
            results: None,
            table_id: None,
            observed_table: None,
            row: None,
            fields: Vec::new(),
            date_picker: None,
            scroll_handle: ScrollHandle::new(),
            _editor_subscription: None,
            _results_subscriptions: Vec::new(),
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    #[cfg(test)]
    pub(crate) fn row(&self) -> Option<usize> {
        self.row
    }

    #[cfg(test)]
    pub(crate) fn field_input(&self, col: usize) -> Option<FieldInput> {
        self.fields.get(col).map(|field| field.input.clone())
    }

    #[cfg(test)]
    pub(crate) fn field_deferred(&self, col: usize) -> bool {
        self.fields.get(col).is_some_and(|field| field.deferred)
    }

    #[cfg(test)]
    pub(crate) fn date_picker(&self) -> Option<Entity<DateTimePicker>> {
        self.date_picker.as_ref().map(|open| open.picker.clone())
    }

    #[cfg(test)]
    pub(crate) fn field_is_expression(&self, col: usize) -> bool {
        self.fields
            .get(col)
            .is_some_and(|field| field.as_expression)
    }

    pub fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open {
            self.apply_fields(window, cx);
            self.open = false;
            self._editor_subscription = None;
            self.attach(None, window, cx);
            self.fields.clear();
            self.date_picker = None;
            self.table_id = None;
            self.row = None;
        } else {
            self.open = true;
            if let Some(editor_panel) = self.editor_panel.upgrade() {
                // A tab switch changes which results the panel shows.
                self._editor_subscription =
                    Some(cx.observe_in(&editor_panel, window, |this, _, window, cx| {
                        this.sync(window, cx)
                    }));
            }
            self.sync(window, cx);
        }
        cx.notify();
    }

    /// Follow `results` and its current table, telling the results panel
    /// whether it is the one shown so its toolbar button reads as on.
    fn attach(
        &mut self,
        results: Option<&Entity<ResultsPanel>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous = self.results.as_ref().and_then(WeakEntity::upgrade);
        let table_state = results.map(|results| results.read(cx).table_state.clone());
        let same_results =
            previous.as_ref().map(Entity::entity_id) == results.map(Entity::entity_id);
        if same_results && self.observed_table == table_state.as_ref().map(Entity::entity_id) {
            return;
        }
        if !same_results {
            if let Some(previous) = previous {
                previous.update(cx, |panel, cx| panel.set_row_detail_shown(false, cx));
            }
            if let Some(results) = results {
                results.update(cx, |panel, cx| panel.set_row_detail_shown(true, cx));
            }
        }
        self.results = results.map(Entity::downgrade);
        self.observed_table = table_state.as_ref().map(Entity::entity_id);
        self._results_subscriptions = match (results, table_state) {
            // The panel follows the selected row and its values, which the
            // table notifies about, and result tab switches, which the
            // results panel does.
            (Some(results), Some(table_state)) => vec![
                cx.observe_in(results, window, |this, _, window, cx| this.sync(window, cx)),
                cx.observe_in(&table_state, window, |this, _, window, cx| {
                    this.sync(window, cx);
                    // The row count and the edited markers can change
                    // without any field changing.
                    cx.notify();
                }),
            ],
            _ => Vec::new(),
        };
    }

    fn active_results(&self, cx: &App) -> Option<Entity<ResultsPanel>> {
        self.editor_panel.upgrade()?.read(cx).active_results_panel()
    }

    /// The selected row, or the row already shown while nothing is selected
    /// (starting a cell edit clears the selection) as long as the table and
    /// row still exist.
    fn target(&self, cx: &App) -> Option<Target> {
        let results = self.active_results(cx)?;
        let table_state = &results.read(cx).table_state;
        let table_id = table_state.entity_id();
        let state = table_state.read(cx);
        let row_count = state.delegate().rows.len();
        let selected = state.selection().rows().last().copied();
        let current = self.row.filter(|_| self.table_id == Some(table_id));
        let row = selected.or(current).filter(|row| *row < row_count);
        Some(Target {
            results,
            table_id,
            row,
        })
    }

    /// Whether the panel shows something other than the grid's current row
    /// and values.
    fn out_of_sync(&self, cx: &App) -> bool {
        if !self.open {
            return false;
        }
        let Some(target) = self.target(cx) else {
            return self.results.is_some();
        };
        let results_id = self.results.as_ref().map(|results| results.entity_id());
        if results_id != Some(target.results.entity_id())
            || self.table_id != Some(target.table_id)
            || self.row != target.row
        {
            return true;
        }
        let Some(row) = target.row else {
            return false;
        };
        let delegate = target.results.read(cx).table_state.read(cx).delegate();
        self.fields.len() != delegate.columns.len()
            || self.fields.iter().enumerate().any(|(col, field)| {
                field.name.as_str() != delegate.columns[col].name.as_str()
                    || field.synced != delegate.stored_cell_value(row, col)
                    || field.deferred != delegate.deferred_size(row, col).is_some()
                    || field.synced_expression != delegate.edit_state.is_expression(row, col)
            })
    }

    /// Refill the panel from the grid. A new table, row or column set
    /// rebuilds the fields; otherwise only fields whose cell changed are
    /// refilled, and a focused field keeps what is being typed into it.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.out_of_sync(cx) {
            return;
        }
        let Some(target) = self.target(cx) else {
            self.attach(None, window, cx);
            self.table_id = None;
            self.row = None;
            self.fields.clear();
            self.date_picker = None;
            cx.notify();
            return;
        };
        let rebuild = self.results.as_ref().map(|results| results.entity_id())
            != Some(target.results.entity_id())
            || self.table_id != Some(target.table_id)
            || self.row != target.row;
        if rebuild {
            // The fields belong to the row being left. A focused one has not
            // seen its blur yet.
            self.apply_fields(window, cx);
        }
        self.attach(Some(&target.results), window, cx);

        let row = target.row;
        let table_state = target.results.read(cx).table_state.clone();
        let columns: Vec<(SharedString, SharedString, Option<ColumnType>)> = {
            let delegate = table_state.read(cx).delegate();
            (0..delegate.columns.len())
                .map(|col| {
                    let column_type = delegate.column_types.get(col).copied();
                    let data_type = delegate
                        .table_column_info(col)
                        .map(|info| info.data_type.clone())
                        .or_else(|| column_type.map(|t| type_label(t).to_string()))
                        .unwrap_or_default();
                    (
                        delegate.columns[col].name.clone(),
                        SharedString::from(data_type),
                        column_type,
                    )
                })
                .collect()
        };
        let (cells, loading): (Vec<CellState>, bool) = {
            let delegate = table_state.read(cx).delegate();
            match row {
                Some(row) => (
                    (0..columns.len())
                        .map(|col| CellState {
                            value: delegate.stored_cell_value(row, col),
                            deferred: delegate.deferred_size(row, col).is_some(),
                            temporal: delegate.temporal_shape(row, col),
                            expression: delegate.edit_state.is_expression(row, col),
                        })
                        .collect(),
                    delegate.is_loading_deferred(row),
                ),
                None => (Vec::new(), false),
            }
        };
        let any_deferred = cells.iter().any(|cell| cell.deferred);
        let rebuild = rebuild
            || self.fields.len() != columns.len()
            || self
                .fields
                .iter()
                .zip(&columns)
                .any(|(field, (name, _, _))| field.name != *name);

        if rebuild {
            self.table_id = Some(target.table_id);
            self.row = row;
            self.date_picker = None;
            self.fields = match row {
                Some(_) => columns
                    .into_iter()
                    .zip(cells)
                    .enumerate()
                    .map(|(col, ((name, data_type, column_type), cell))| {
                        let is_json = is_json(column_type, cell.value.as_deref());
                        let (input, subscription) =
                            Self::field_input_for(col, is_json, cell.value.as_deref(), window, cx);
                        DetailField {
                            name,
                            data_type,
                            column_type,
                            is_json,
                            deferred: cell.deferred,
                            input,
                            synced: cell.value,
                            temporal: cell.temporal,
                            as_expression: cell.expression,
                            synced_expression: cell.expression,
                            _subscription: subscription,
                        }
                    })
                    .collect(),
                None => Vec::new(),
            };
            self.scroll_handle = ScrollHandle::new();
            // Fetch what the previews stand for, which refills the fields
            // once it arrives.
            if let Some(row) = row
                && any_deferred
                && !loading
            {
                target.results.update(cx, |panel, cx| {
                    panel.load_deferred_values_then([row], None, window, cx, |_, _, _| {})
                });
            }
        } else {
            for (col, (field, cell)) in self.fields.iter_mut().zip(cells).enumerate() {
                let CellState {
                    value,
                    deferred,
                    temporal,
                    expression,
                } = cell;
                field.deferred = deferred;
                field.temporal = temporal;
                if field.synced == value && field.synced_expression == expression {
                    continue;
                }
                field.as_expression = expression;
                field.synced_expression = expression;
                if field.synced == value {
                    continue;
                }
                if !field.input.focus_handle(cx).is_focused(window) {
                    field.is_json = is_json(field.column_type, value.as_deref());
                    if field.is_json == field.input.is_json() {
                        let text = field_text(value.as_deref(), field.is_json);
                        field.input.set_value(text, value.is_none(), window, cx);
                    } else {
                        // Text that became a JSON document, or stopped being
                        // one, needs the other kind of input.
                        let (input, subscription) =
                            Self::field_input_for(col, field.is_json, value.as_deref(), window, cx);
                        field.input = input;
                        field._subscription = subscription;
                    }
                }
                field.synced = value;
            }
        }
        cx.notify();
    }

    /// The input for one field, filled with `value`, and the subscription
    /// that applies what is typed into it.
    fn field_input_for(
        col: usize,
        is_json: bool,
        value: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (FieldInput, Subscription) {
        let text = field_text(value, is_json);
        let placeholder = if value.is_none() { "NULL" } else { "" };
        let on_event = move |this: &mut Self,
                             focus_handle: FocusHandle,
                             event: &InputEvent,
                             window: &mut Window,
                             cx: &mut Context<Self>| {
            match event {
                // Only typing applies: text the panel sets itself arrives
                // while the field does not have focus.
                InputEvent::Change if focus_handle.is_focused(window) => {
                    this.apply_field(col, window, cx)
                }
                InputEvent::Blur => this.apply_field(col, window, cx),
                _ => {}
            }
        };
        if is_json {
            let input = cx.new(|cx| {
                EditorState::new(window, cx)
                    .language("json")
                    .line_number(false)
                    .folding(false)
                    .soft_wrap(true)
                    .placeholder(placeholder)
                    .default_value(text)
            });
            let subscription =
                cx.subscribe_in(&input, window, move |this, input, event, window, cx| {
                    on_event(this, input.focus_handle(cx), event, window, cx)
                });
            (FieldInput::Json(input), subscription)
        } else {
            let input = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .auto_grow(1, 12)
                    .placeholder(placeholder)
                    .default_value(text)
            });
            let subscription =
                cx.subscribe_in(&input, window, move |this, input, event, window, cx| {
                    on_event(this, input.focus_handle(cx), event, window, cx)
                });
            (FieldInput::Text(input), subscription)
        }
    }

    /// Apply one field's text as a pending edit of its cell. Text that still
    /// says what the cell holds changes nothing.
    fn apply_field(&mut self, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(results) = self.results.as_ref().and_then(WeakEntity::upgrade) else {
            return;
        };
        let (Some(row), Some(field)) = (self.row, self.fields.get(col)) else {
            return;
        };
        if field.deferred || self.table_id != Some(results.read(cx).table_state.entity_id()) {
            return;
        }
        let text = field.input.value(cx);
        let as_expression = field.as_expression;
        // SQL is sent as written, so its layout is not JSON's to normalize.
        let changed = field_change(
            &text,
            field.synced.as_deref(),
            field.is_json && !as_expression,
        );
        let value = match changed {
            Some(value) => value,
            // Only the kind changed. An empty field is no expression.
            None if as_expression != field.synced_expression
                && !(as_expression && text.is_empty()) =>
            {
                field.synced.clone().unwrap_or(text)
            }
            None => return,
        };
        let applied = results.update(cx, |panel, cx| {
            panel.apply_row_detail_edit(row, col, value, as_expression, cx)
        });
        if !applied {
            // Not editable: put the cell's value back rather than leave text
            // that will never be saved.
            let text = field_text(field.synced.as_deref(), field.is_json);
            field
                .input
                .set_value(text, field.synced.is_none(), window, cx);
            if let Some(field) = self.fields.get_mut(col) {
                field.as_expression = field.synced_expression;
            }
        }
    }

    /// Switch a field between a value and SQL the server evaluates, applying
    /// the switch to its cell at once.
    pub(crate) fn toggle_expression(
        &mut self,
        col: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(field) = self.fields.get_mut(col) else {
            return;
        };
        field.as_expression = !field.as_expression;
        self.apply_field(col, window, cx);
        cx.notify();
    }

    /// The SQL toggle's shortcut, for the field that has focus.
    fn on_toggle_expression(
        &mut self,
        _: &ToggleCellExpression,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(col) = self
            .fields
            .iter()
            .position(|field| field.input.focus_handle(cx).is_focused(window))
        {
            self.toggle_expression(col, window, cx);
        }
    }

    /// Open the date and time picker on a field, starting from its text.
    pub(crate) fn open_date_picker(
        &mut self,
        col: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(field) = self.fields.get(col) else {
            return;
        };
        let Some(shape) = field.temporal else {
            return;
        };
        let text = field.input.value(cx);
        let time_zone = results_settings(cx).time_zone;
        let picker = cx.new(|cx| {
            DateTimePicker::new(shape, TemporalValue::parse(&text), time_zone, window, cx)
        });
        let subscription = cx.subscribe_in(&picker, window, move |this, _, event, window, cx| {
            this.date_picker = None;
            if let DateTimePickerEvent::Pick(value) = event {
                this.pick_date(col, value.to_edit_text(), window, cx);
            }
            cx.notify();
        });
        if let Some(focus_handle) = picker.read(cx).initial_focus(cx) {
            focus_handle.focus(window, cx);
        }
        self.date_picker = Some(OpenDatePicker {
            col,
            picker,
            _subscription: subscription,
        });
        cx.notify();
    }

    /// A picked value replaces the field's text and is applied at once. It is
    /// data, never SQL to evaluate.
    fn pick_date(&mut self, col: usize, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.fields.get_mut(col) else {
            return;
        };
        field.as_expression = false;
        field.input.set_value(text, false, window, cx);
        self.apply_field(col, window, cx);
    }

    /// Apply every field, for when the panel is about to show another row or
    /// close and a focused field will not see its blur first.
    fn apply_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for col in 0..self.fields.len() {
            self.apply_field(col, window, cx);
        }
    }

    /// Show the row `delta` away from the current one, selecting it in the
    /// grid, and keep focus on the same field.
    fn move_row(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(results) = self.results.as_ref().and_then(WeakEntity::upgrade) else {
            return;
        };
        let Some(row) = self.row else {
            return;
        };
        let focused = self
            .fields
            .iter()
            .position(|field| field.input.focus_handle(cx).is_focused(window));
        let table_state = results.read(cx).table_state.clone();
        let row_count = table_state.read(cx).delegate().rows.len();
        let Some(target) = row.checked_add_signed(delta).filter(|row| *row < row_count) else {
            return;
        };
        self.apply_fields(window, cx);
        let col = table_state
            .read(cx)
            .selection()
            .cell()
            .map_or(0, |(_, col)| col);
        table_state.update(cx, |state, cx| {
            state.set_selection(TableSelection::Cell(target, col), cx);
        });
        self.sync(window, cx);
        if let Some(field) = focused.and_then(|col| self.fields.get(col)) {
            field.input.focus_handle(cx).focus(window, cx);
        }
    }

    fn on_next_row(&mut self, _: &RowDetailNextRow, window: &mut Window, cx: &mut Context<Self>) {
        self.move_row(1, window, cx);
    }

    fn on_previous_row(
        &mut self,
        _: &RowDetailPreviousRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_row(-1, window, cx);
    }
}

impl Render for RowDetailPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let border = cx.theme().border;
        let muted_foreground = cx.theme().muted_foreground;
        let table_state = self
            .results
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .filter(|_| self.table_id.is_some())
            .map(|results| results.read(cx).table_state.clone());
        let (row_count, editable) = table_state.as_ref().map_or((0, false), |table_state| {
            let delegate = table_state.read(cx).delegate();
            (delegate.rows.len(), delegate.is_editable())
        });
        let row = self.row;
        let edited: Vec<bool> = (0..self.fields.len())
            .map(|col| {
                row.zip(table_state.as_ref())
                    .is_some_and(|(row, table_state)| {
                        table_state
                            .read(cx)
                            .delegate()
                            .edit_state
                            .is_edited(row, col)
                    })
            })
            .collect();
        let empty_text = if table_state.is_some() {
            t!("results.row_detail.no_row")
        } else {
            t!("results.row_detail.no_results")
        };

        v_flex()
            .key_context(ROW_DETAIL_CONTEXT)
            .on_action(cx.listener(Self::on_next_row))
            .on_action(cx.listener(Self::on_previous_row))
            .on_action(cx.listener(Self::on_toggle_expression))
            .size_full()
            .min_w_0()
            .child(
                h_flex()
                    .flex_shrink_0()
                    .h(px(36.))
                    .px_2()
                    .gap_1()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .pl_1()
                            .text_sm()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .truncate()
                            .child(match row {
                                Some(row) => t!(
                                    "results.row_detail.row_of",
                                    row = row + 1,
                                    count = row_count
                                ),
                                None => t!("results.row_detail.title"),
                            }),
                    )
                    .child(
                        Button::new("row-detail-previous")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronUp)
                            .tooltip(t!("results.row_detail.previous_row"))
                            .disabled(row.is_none_or(|row| row == 0))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.move_row(-1, window, cx);
                            })),
                    )
                    .child(
                        Button::new("row-detail-next")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronDown)
                            .tooltip(t!("results.row_detail.next_row"))
                            .disabled(row.is_none_or(|row| row + 1 >= row_count))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.move_row(1, window, cx);
                            })),
                    ),
            )
            .child(if row.is_some() {
                div()
                    .id("row-detail-fields")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(
                        v_flex()
                            .p_3()
                            .gap_3()
                            .children(self.fields.iter().enumerate().map(|(col, field)| {
                                v_flex()
                                    .gap_1()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .text_sm()
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .truncate()
                                                    .child(field.name.clone()),
                                            )
                                            .child(
                                                h_flex()
                                                    .flex_shrink_0()
                                                    .gap_1()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(muted_foreground)
                                                            .child(if field.deferred {
                                                                SharedString::from(t!(
                                                                "results.row_detail.loading_value"
                                                            ))
                                                            } else {
                                                                field.data_type.clone()
                                                            }),
                                                    )
                                                    .when(editable && !field.deferred, |this| {
                                                        this.child(self.render_field_actions(
                                                            col, field, cx,
                                                        ))
                                                    }),
                                            ),
                                    )
                                    .child(render_field_input(
                                        &field.input,
                                        !editable || field.deferred,
                                        edited.get(col).copied().unwrap_or(false),
                                        cx,
                                    ))
                            })),
                    )
                    .into_any_element()
            } else {
                div()
                    .flex_1()
                    .p_3()
                    .text_sm()
                    .text_color(muted_foreground)
                    .child(empty_text)
                    .into_any_element()
            })
    }
}

impl RowDetailPanel {
    /// The SQL toggle of a field and, for a date or time, the picker, as the
    /// grid's cell editor offers them.
    fn render_field_actions(
        &self,
        col: usize,
        field: &DetailField,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let picker = self
            .date_picker
            .as_ref()
            .filter(|open| open.col == col)
            .map(|open| open.picker.clone());
        h_flex()
            .gap_0p5()
            .child(
                Button::new(("row-detail-expression", col))
                    .label("SQL")
                    .ghost()
                    .xsmall()
                    .selected(field.as_expression)
                    .tooltip_with_action(
                        t!("results.cell_edit.expression_tooltip"),
                        &ToggleCellExpression,
                        Some(ROW_DETAIL_CONTEXT),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.toggle_expression(col, window, cx);
                    })),
            )
            .when_some(field.temporal, |this, shape| {
                let panel = cx.entity();
                this.child(
                    Popover::new(("row-detail-date-picker", col))
                        .anchor(gpui::Anchor::TopRight)
                        .open(picker.is_some())
                        .on_open_change(move |open, window, cx| {
                            panel.update(cx, |this, cx| {
                                if *open {
                                    this.open_date_picker(col, window, cx);
                                } else if this.date_picker.take().is_some() {
                                    cx.notify();
                                }
                            });
                        })
                        .trigger(
                            Button::new(("row-detail-date-picker-trigger", col))
                                .icon(IconName::Calendar)
                                .ghost()
                                .xsmall()
                                .tooltip(match shape {
                                    TemporalShape::Date => t!("results.cell_edit.pick_date"),
                                    TemporalShape::Time => t!("results.cell_edit.pick_time"),
                                    TemporalShape::Timestamp
                                    | TemporalShape::TimestampWithTimeZone => {
                                        t!("results.cell_edit.pick_date_and_time")
                                    }
                                }),
                        )
                        .content(move |_, _, _| {
                            div().when_some(picker.clone(), |this, picker| this.child(picker))
                        }),
                )
            })
    }
}

/// What the grid holds for one cell of the row shown.
struct CellState {
    value: Option<String>,
    deferred: bool,
    temporal: Option<TemporalShape>,
    expression: bool,
}

/// Read only rather than disabled: a value that cannot be edited can still
/// be selected and copied. Fields use the grid's monospaced font.
fn render_field_input(
    input: &FieldInput,
    read_only: bool,
    edited: bool,
    cx: &App,
) -> gpui::AnyElement {
    let theme = cx.theme();
    let font = theme.mono_font_family.clone();
    let yellow = theme.yellow;
    // A pending edit is marked as the grid marks its cell, in yellow, but on
    // the input's own border so marking it moves nothing.
    match input {
        FieldInput::Text(input) => Textarea::new(input)
            .small()
            .readonly(read_only)
            .font_family(font)
            .text_size(px(12.))
            .when(edited, |this| this.border_color(yellow))
            .into_any_element(),
        FieldInput::Json(input) => {
            // The code editor does not grow with its text, so it is sized to
            // its lines up to a cap, past which it scrolls.
            let lines = input.read(cx).text().lines_len().clamp(3, 16);
            Editor::new(input)
                .small()
                .readonly(read_only)
                .h(px(lines as f32 * 18. + 10.))
                .font_family(font)
                .text_size(px(12.))
                .when(edited, |this| this.border_color(yellow))
                .into_any_element()
        }
    }
}

impl ResultsPanel {
    pub(crate) fn set_row_detail_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        if self.row_detail_shown != shown {
            self.row_detail_shown = shown;
            cx.notify();
        }
    }

    /// Store `value` in a cell as a pending edit from the row detail panel.
    /// Returns false when the results cannot be edited now.
    fn apply_row_detail_edit(
        &mut self,
        row: usize,
        col: usize,
        value: String,
        as_expression: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.commit_in_progress || !self.is_editable(cx) {
            return false;
        }
        // A grid cell editor open elsewhere owns `editing_cell`; finish it so
        // this edit does not overwrite its state.
        if let Some(cell) = self.get_current_editing_cell(cx)
            && cell != (row, col)
        {
            self.finalize_active_cell_edit(cx);
            self.table_state.update(cx, |state, cx| {
                state.delegate_mut().edit_state.stop_editing();
                state.refresh(cx);
            });
        }
        self.table_state.update(cx, |state, _| {
            let delegate = state.delegate_mut();
            delegate.start_editing_cell(row, col);
            // The commit reads the kind of the cell being edited.
            delegate.edit_state.editing_as_expression = as_expression;
        });
        self.commit_cell_edit(row, col, value, cx);
        true
    }
}

/// A label for a column's type when the result carries no table metadata,
/// as for a query over several tables. These are SQL type names, which stay
/// as they are in every language like the server's own.
fn type_label(column_type: ColumnType) -> &'static str {
    match column_type {
        ColumnType::Integer => "integer",
        ColumnType::UnsignedInteger => "unsigned",
        ColumnType::Numeric => "numeric",
        ColumnType::Text => "text",
        ColumnType::Boolean => "boolean",
        ColumnType::DateTime => "timestamp",
        ColumnType::Uuid => "uuid",
        ColumnType::Json => "json",
        ColumnType::Array => "array",
        ColumnType::Binary => "binary",
        ColumnType::KeyValue => "hstore",
        ColumnType::Geometry => "geometry",
        ColumnType::Unknown => "",
    }
}

/// Whether a field edits its value as JSON: a JSON column, or a text value
/// holding a JSON object or array, as the grid's expanded editor decides.
fn is_json(column_type: Option<ColumnType>, value: Option<&str>) -> bool {
    match column_type {
        Some(ColumnType::Json) => true,
        Some(ColumnType::Text) => value.is_some_and(is_json_document),
        _ => false,
    }
}

/// The text a field shows for a cell value. NULL shows as an empty field with
/// a NULL placeholder. JSON is pretty printed so nested values get room.
fn field_text(value: Option<&str>, is_json: bool) -> String {
    match value {
        Some(value) if is_json => format_json(value).unwrap_or_else(|| value.to_string()),
        Some(value) => value.to_string(),
        None => String::new(),
    }
}

/// The value to store for a field's text, or `None` when the text still says
/// what `synced` holds. JSON compares without its layout, so reformatting is
/// no change, and a changed document is stored compact as the grid's editor
/// stores it. Neither touches key order or the digits of numbers.
fn field_change(text: &str, synced: Option<&str>, is_json: bool) -> Option<String> {
    let Some(synced) = synced else {
        // An empty field over NULL is still NULL.
        return (!text.is_empty()).then(|| text.to_string());
    };
    if text == synced {
        return None;
    }
    if is_json && let Some(compact) = minify_json(text) {
        if minify_json(synced).as_deref() == Some(compact.as_str()) {
            return None;
        }
        return Some(compact);
    }
    Some(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::{field_change, field_text, is_json};
    use blanco_core::connection_trait::ColumnType;

    #[test]
    fn field_change_ignores_untouched_and_reformatted_values() {
        assert_eq!(field_change("", None, false), None);
        assert_eq!(field_change("x", None, false), Some("x".to_string()));
        assert_eq!(field_change("a", Some("a"), false), None);
        assert_eq!(field_change("", Some("a"), false), Some(String::new()));
        // Pretty printed JSON is the same document.
        assert_eq!(
            field_change("{\n  \"a\": 1\n}", Some("{\"a\":1}"), true),
            None
        );
        assert_eq!(
            field_change("{\n  \"a\": 2\n}", Some("{\"a\":1}"), true),
            Some("{\"a\":2}".to_string())
        );
        // Text that is not JSON is stored as typed.
        assert_eq!(
            field_change("{oops", Some("{\"a\":1}"), true),
            Some("{oops".to_string())
        );
    }

    #[test]
    fn json_fields_keep_key_order_and_number_digits() {
        let stored = r#"{"z":1.10,"a":12345678901234567890123,"e":1e2}"#;
        let shown = field_text(Some(stored), true);
        assert_eq!(field_change(&shown, Some(stored), true), None);
        let edited = shown.replace("1.10", "2.50");
        assert_eq!(
            field_change(&edited, Some(stored), true).as_deref(),
            Some(r#"{"z":2.50,"a":12345678901234567890123,"e":1e2}"#)
        );
    }

    #[test]
    fn text_holding_a_json_document_edits_as_json() {
        assert!(is_json(Some(ColumnType::Text), Some(r#"{"a":1}"#)));
        assert!(!is_json(Some(ColumnType::Text), Some("42")));
        assert!(!is_json(Some(ColumnType::Text), None));
        assert!(is_json(Some(ColumnType::Json), None));
        assert!(!is_json(Some(ColumnType::Integer), Some("[1]")));
    }
}
