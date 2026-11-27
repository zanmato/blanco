//! "Select for comparison" / "Compare with selected" on result cells and rows,
//! opening a side by side diff dialog.

use gpui::{
    AppContext as _, Context, IntoElement, ParentElement as _, SharedString, Styled as _, Window,
    div, px,
};
use gpui_component::{
    ActiveTheme as _, StyledExt as _, WindowExt as _,
    button::Button,
    dialog::{DialogClose, DialogFooter},
    diff::{Diff, DiffFile, DiffMode, DiffParseError, DiffState},
    h_flex,
    notification::NotificationType,
};
use similar::TextDiff;

use blanco_core::connection_trait::ColumnType;

use crate::app::{
    ClearCompareSelection, CompareCellWithSelected, CompareRowWithSelected, SelectCellForCompare,
    SelectRowForCompare,
};

use super::{ResultsPanel, ResultsTableDelegate};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareKind {
    Cell,
    Row,
}

/// One side of a comparison: the text to diff and how to present it.
/// `language` is a registered highlighter language name (e.g. `"json"`), or
/// `None` for plain text.
pub struct DiffSource {
    pub title: SharedString,
    pub text: String,
    pub language: Option<SharedString>,
}

/// The path the compared value goes by in its patch. The diff shows the two
/// sources' titles in its header instead, since a title such as
/// `meta (row 1)` is no path a patch can carry.
const COMPARED_PATH: &str = "value";

/// The comparison of `left` with `right` as one file for gpui-component's
/// diff, which shows patches but does not compute them. Every line of both
/// values goes into the patch, so the diff can reveal the unchanged lines it
/// folds away.
pub fn compare_file(left: &DiffSource, right: &DiffSource) -> Result<DiffFile, DiffParseError> {
    // A missing trailing newline would otherwise make the last lines differ
    // ("a\n" vs "a"), which is noise when comparing values.
    let terminated = |text: &str| {
        if text.is_empty() || text.ends_with('\n') {
            text.to_string()
        } else {
            format!("{text}\n")
        }
    };
    let (left_text, right_text) = (terminated(&left.text), terminated(&right.text));
    let file = if left_text == right_text {
        DiffFile::unchanged(COMPARED_PATH, &left_text)
    } else {
        let context = left_text.lines().count().max(right_text.lines().count());
        let patch = TextDiff::from_lines(left_text.as_str(), right_text.as_str())
            .unified_diff()
            .context_radius(context)
            .header(&format!("a/{COMPARED_PATH}"), &format!("b/{COMPARED_PATH}"))
            .to_string();
        DiffFile::parse(&patch)?
            .into_iter()
            .next()
            .unwrap_or_else(|| DiffFile::unchanged(COMPARED_PATH, &left_text))
    };
    let language = left.language.clone().or_else(|| right.language.clone());
    Ok(match language {
        Some(language) => file.with_language(language),
        None => file,
    })
}

/// The diff's file header: both sides' titles and the counts of changed lines.
fn compare_header(
    left_title: SharedString,
    right_title: SharedString,
    file: &DiffFile,
    cx: &gpui::App,
) -> impl IntoElement + use<> {
    let title = |text: SharedString| div().min_w(px(0.)).truncate().child(text);
    let changes = if file.additions() == 0 && file.deletions() == 0 {
        div()
            .text_color(cx.theme().muted_foreground)
            .child(t!("results.compare.no_differences"))
            .into_any_element()
    } else {
        h_flex()
            .gap_2()
            .font_family(cx.theme().mono_font_family.clone())
            .child(
                div()
                    .text_color(cx.theme().success)
                    .child(format!("+{}", file.additions())),
            )
            .child(
                div()
                    .text_color(cx.theme().danger)
                    .child(format!("-{}", file.deletions())),
            )
            .into_any_element()
    };
    h_flex()
        .flex_1()
        .min_w(px(0.))
        .gap_2()
        .text_sm()
        .child(
            h_flex()
                .flex_1()
                .min_w(px(0.))
                .gap_2()
                .font_semibold()
                .child(title(left_title))
                .child(div().text_color(cx.theme().muted_foreground).child("→"))
                .child(title(right_title)),
        )
        .child(div().flex_shrink_0().text_xs().child(changes))
}

/// Snapshot of the first half of a comparison. Holding the text rather than a
/// cell coordinate keeps it valid across result tabs and query re-runs.
pub struct CompareSelection {
    pub kind: CompareKind,
    pub source: DiffSource,
}

/// Pretty print `text` when it parses as JSON, otherwise return it unchanged.
pub fn pretty_json_or_original(text: String) -> String {
    super::json_text::format_json(&text).unwrap_or(text)
}

/// The value the grid currently shows for a cell: a pending edit wins over
/// the loaded value. `None` is SQL NULL.
fn displayed_value(
    delegate: &ResultsTableDelegate,
    row: usize,
    col: usize,
) -> Option<Option<String>> {
    if delegate.edit_state.is_edited(row, col) {
        return delegate.edit_state.get_edited_value(row, col).cloned();
    }
    delegate.rows.get(row)?.get(col).cloned()
}

fn is_json_column(delegate: &ResultsTableDelegate, col: usize) -> bool {
    delegate.column_types.get(col) == Some(&ColumnType::Json)
}

pub fn cell_compare_source(
    delegate: &ResultsTableDelegate,
    row: usize,
    col: usize,
) -> Option<DiffSource> {
    let value = displayed_value(delegate, row, col)?;
    let column_name = delegate
        .columns
        .get(col)
        .map(|column| column.name.to_string())
        .unwrap_or_else(|| t!("results.common.unnamed_column", number = col + 1).into_owned());
    let is_json = is_json_column(delegate, col);
    let text = match value {
        None => "NULL".to_string(),
        Some(text) if is_json => pretty_json_or_original(text),
        Some(text) => text,
    };
    Some(DiffSource {
        title: t!(
            "results.compare.cell_title",
            column = column_name,
            row = row + 1
        )
        .into(),
        text,
        language: is_json.then(|| SharedString::from("json")),
    })
}

/// Render a row as one `column: value` line per column. JSON values are
/// pretty printed and indented under the column name so the diff aligns by
/// JSON line rather than treating the whole document as one changed line.
pub fn row_compare_source(delegate: &ResultsTableDelegate, row: usize) -> Option<DiffSource> {
    if row >= delegate.rows.len() {
        return None;
    }
    let mut lines = Vec::new();
    for (col, column) in delegate.columns.iter().enumerate() {
        let name = column.name.as_ref();
        match displayed_value(delegate, row, col).flatten() {
            None => lines.push(format!("{name}: NULL")),
            Some(text) if is_json_column(delegate, col) => {
                let pretty = pretty_json_or_original(text);
                if pretty.contains('\n') {
                    lines.push(format!("{name}:"));
                    lines.extend(pretty.lines().map(|line| format!("  {line}")));
                } else {
                    lines.push(format!("{name}: {pretty}"));
                }
            }
            Some(text) => lines.push(format!("{name}: {text}")),
        }
    }
    Some(DiffSource {
        title: t!("results.compare.row_title", row = row + 1).into(),
        text: lines.join("\n"),
        language: None,
    })
}

impl ResultsPanel {
    pub(super) fn compare_selection_kind(&self) -> Option<CompareKind> {
        self.compare_selection
            .as_ref()
            .map(|selection| selection.kind)
    }

    /// Push the panel wide selection kind into every tab's delegate so each
    /// table's context menu offers the matching "Compare with Selected" item.
    pub(super) fn sync_compare_selection_kind(&mut self, cx: &mut Context<Self>) {
        let kind = self.compare_selection_kind();
        for tab in &self.result_tabs {
            tab.table_state.update(cx, |state, _cx| {
                state.delegate_mut().compare_selection_kind = kind;
            });
        }
    }

    fn set_compare_selection(
        &mut self,
        kind: CompareKind,
        source: Option<DiffSource>,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = source else {
            tracing::warn!("Nothing to select for comparison at the requested position");
            return;
        };
        self.compare_selection = Some(CompareSelection { kind, source });
        self.sync_compare_selection_kind(cx);
        cx.notify();
    }

    pub(super) fn on_select_cell_for_compare(
        &mut self,
        action: &SelectCellForCompare,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.defer_action(
            [action.row],
            Some(action.col),
            action,
            window,
            cx,
            Self::on_select_cell_for_compare,
        ) {
            return;
        }
        let source =
            cell_compare_source(self.table_state.read(cx).delegate(), action.row, action.col);
        self.set_compare_selection(CompareKind::Cell, source, cx);
    }

    pub(super) fn on_select_row_for_compare(
        &mut self,
        action: &SelectRowForCompare,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.defer_action(
            [action.row],
            None,
            action,
            window,
            cx,
            Self::on_select_row_for_compare,
        ) {
            return;
        }
        let source = row_compare_source(self.table_state.read(cx).delegate(), action.row);
        self.set_compare_selection(CompareKind::Row, source, cx);
    }

    pub(super) fn on_clear_compare_selection(
        &mut self,
        _action: &ClearCompareSelection,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_compare_selection(cx);
    }

    /// Forget the cell or row picked to compare with.
    pub(crate) fn clear_compare_selection(&mut self, cx: &mut Context<Self>) {
        self.compare_selection = None;
        self.sync_compare_selection_kind(cx);
        cx.notify();
    }

    pub(super) fn on_compare_cell_with_selected(
        &mut self,
        action: &CompareCellWithSelected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.defer_action(
            [action.row],
            Some(action.col),
            action,
            window,
            cx,
            Self::on_compare_cell_with_selected,
        ) {
            return;
        }
        let right =
            cell_compare_source(self.table_state.read(cx).delegate(), action.row, action.col);
        self.open_compare_dialog(CompareKind::Cell, right, window, cx);
    }

    pub(super) fn on_compare_row_with_selected(
        &mut self,
        action: &CompareRowWithSelected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.defer_action(
            [action.row],
            None,
            action,
            window,
            cx,
            Self::on_compare_row_with_selected,
        ) {
            return;
        }
        let right = row_compare_source(self.table_state.read(cx).delegate(), action.row);
        self.open_compare_dialog(CompareKind::Row, right, window, cx);
    }

    /// Diff the stored selection (left) against `right`. The selection is kept
    /// so the same base can be compared against several targets in turn.
    fn open_compare_dialog(
        &mut self,
        kind: CompareKind,
        right: Option<DiffSource>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = self.compare_selection.as_ref().filter(|s| s.kind == kind) else {
            tracing::warn!("Compare requested without a matching comparison selection");
            return;
        };
        let Some(right) = right else {
            tracing::warn!("Nothing to compare at the requested position");
            return;
        };
        let left = &selection.source;
        let file = match compare_file(left, &right) {
            Ok(file) => file,
            Err(error) => {
                tracing::error!("The comparison's patch did not parse: {error}");
                let message: SharedString =
                    t!("results.compare.patch_failed", error = error.to_string()).into();
                window.push_notification((NotificationType::Error, message), cx);
                return;
            }
        };
        let (left_title, right_title) = (left.title.clone(), right.title);

        let diff = cx.new(|cx| DiffState::new([file], cx).with_mode(DiffMode::Split));
        self.last_diff = Some(diff.clone());
        window.open_dialog(cx, move |dialog, _window, _cx| {
            let (left_title, right_title) = (left_title.clone(), right_title.clone());
            dialog
                .title(t!("results.compare.title"))
                .w(px(1100.))
                .h(px(700.))
                .child(
                    Diff::new(&diff)
                        .render_header(move |file, _window, cx| {
                            compare_header(left_title.clone(), right_title.clone(), file, cx)
                        })
                        .size_full(),
                )
                .footer(
                    DialogFooter::new().child(
                        DialogClose::new().child(
                            Button::new("close")
                                .label(t!("results.compare.close"))
                                .outline(),
                        ),
                    ),
                )
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blanco_ui::table::Column;

    fn delegate(
        columns: &[(&str, ColumnType)],
        rows: Vec<Vec<Option<&str>>>,
    ) -> ResultsTableDelegate {
        let mut delegate = ResultsTableDelegate::default();
        delegate.columns = columns
            .iter()
            .enumerate()
            .map(|(i, (name, _))| Column::new(format!("col_{}", i + 1), name.to_string()))
            .collect();
        delegate.column_types = columns.iter().map(|(_, kind)| *kind).collect();
        delegate.rows = rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|cell| cell.map(str::to_string))
                    .collect()
            })
            .collect();
        delegate
    }

    #[test]
    fn row_source_lists_columns_in_order_with_null_and_pretty_json() {
        let delegate = delegate(
            &[
                ("id", ColumnType::Integer),
                ("meta", ColumnType::Json),
                ("note", ColumnType::Text),
            ],
            vec![vec![Some("42"), Some(r#"{"plan":"pro"}"#), None]],
        );
        let source = row_compare_source(&delegate, 0).expect("row exists");
        assert_eq!(source.title.as_ref(), "Row 1");
        assert_eq!(
            source.text,
            "id: 42\nmeta:\n  {\n    \"plan\": \"pro\"\n  }\nnote: NULL"
        );
        assert!(source.language.is_none());
        assert!(row_compare_source(&delegate, 1).is_none());
    }

    #[test]
    fn cell_source_pretty_prints_json_and_prefers_pending_edit() {
        let mut delegate = delegate(
            &[("meta", ColumnType::Json)],
            vec![vec![Some(r#"{"a":1}"#)]],
        );
        let source = cell_compare_source(&delegate, 0, 0).expect("cell exists");
        assert_eq!(source.text, "{\n  \"a\": 1\n}");
        assert_eq!(source.language.as_deref(), Some("json"));
        assert_eq!(source.title.as_ref(), "meta (row 1)");

        delegate.update_cell_value(0, 0, Some(r#"{"a":2}"#.to_string()));
        let source = cell_compare_source(&delegate, 0, 0).expect("cell exists");
        assert_eq!(source.text, "{\n  \"a\": 2\n}");

        let delegate = delegate_null();
        let source = cell_compare_source(&delegate, 0, 0).expect("cell exists");
        assert_eq!(source.text, "NULL");
        assert!(source.language.is_none());
    }

    fn source(text: &str) -> DiffSource {
        DiffSource {
            title: "side".into(),
            text: text.to_string(),
            language: None,
        }
    }

    #[test]
    fn compare_file_counts_changed_lines_and_keeps_every_line() {
        let file = compare_file(&source("a\nb\nc\nd"), &source("a\nB\nc\nd\ne"))
            .expect("the patch parses");
        assert_eq!(file.additions(), 2);
        assert_eq!(file.deletions(), 1);
        assert_eq!(file.path().as_ref(), COMPARED_PATH);
    }

    #[test]
    fn compare_file_of_equal_values_has_no_changes() {
        // Only the trailing newline differs, which is not a difference.
        let file = compare_file(&source("same\nlines"), &source("same\nlines\n"))
            .expect("the patch parses");
        assert_eq!((file.additions(), file.deletions()), (0, 0));
    }

    fn delegate_null() -> ResultsTableDelegate {
        delegate(&[("note", ColumnType::Text)], vec![vec![None]])
    }
}
