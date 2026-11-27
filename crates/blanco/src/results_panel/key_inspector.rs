//! The value of one Redis key: read a page at a time, filtered, and edited
//! in a side panel, along with its TTL, name and existence.

use std::ops::Range;

use blanco_core::{
    EnvironmentType, KeyEdit, KeyValueResult, RedisBytes, RedisElement, RedisType, RedisValue,
};
use database::{DatabaseService, DatabaseServiceTrait as _};
use gpui::{
    App, AppContext as _, ClipboardItem, Context, Entity, EventEmitter, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, UniformListScrollHandle, Window, div, prelude::FluentBuilder as _,
    px, uniform_list,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::{DialogAction, DialogClose, DialogFooter},
    h_flex,
    input::{Editor, EditorState, Input, InputEvent, InputState},
    notification::NotificationType,
    v_flex,
};

use crate::result_ext::ResultExt as _;

/// Characters of a value a row shows. The side panel shows all of it.
const ROW_PREVIEW_CHARACTERS: usize = 300;

pub enum KeyInspectorEvent {
    /// The key took another name, which names the result tab.
    Renamed(String),
}

/// Which element the side panel edits.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EditTarget {
    New,
    Existing(usize),
}

/// The side panel's inputs for one element.
pub(super) struct ElementEditor {
    target: EditTarget,
    /// The hash field or set, sorted set or stream member being edited.
    pub(super) name: Option<Entity<InputState>>,
    pub(super) value: Entity<EditorState>,
    score: Option<Entity<InputState>>,
    /// The name and value are edited as hex because they are binary.
    name_binary: bool,
    value_binary: bool,
    /// The value is shown decoded and stored back as compact JSON.
    value_json: bool,
    /// The value is shown decoded from a format it cannot be written back
    /// in, so it is read only.
    read_only: bool,
}

pub struct KeyInspector {
    connection_id: i64,
    database_name: String,
    environment_type: Option<EnvironmentType>,
    result: KeyValueResult,
    /// A page or reload is being read.
    pub(super) loading: bool,
    pub(super) filter_input: Entity<InputState>,
    /// Indexes into the value of the elements the filter keeps.
    pub(super) visible: Vec<usize>,
    selected: Option<usize>,
    pub(super) editor: Option<ElementEditor>,
    /// Show the stored bytes of a string instead of what they decode to.
    show_stored: bool,
    scroll_handle: UniformListScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<KeyInspectorEvent> for KeyInspector {}

/// One line of a value for a row.
fn preview(text: &str) -> SharedString {
    let mut line: String = text
        .chars()
        .take(ROW_PREVIEW_CHARACTERS)
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    if text.chars().nth(ROW_PREVIEW_CHARACTERS).is_some() {
        line.push('…');
    }
    line.into()
}

fn stream_fields_text(fields: &[(RedisElement, RedisElement)]) -> String {
    fields
        .iter()
        .map(|(field, value)| format!("{}={}", field.shown(), value.shown()))
        .collect::<Vec<_>>()
        .join("  ")
}

/// The text the side panel edits for an element, and how it is written
/// back: as hex, as JSON or not at all.
fn editable_text(element: &RedisElement) -> (String, bool, bool, bool) {
    match &element.decoded {
        Some(decoded) if decoded.is_json_only() => (decoded.text.clone(), false, true, false),
        Some(decoded) => (decoded.text.clone(), false, false, true),
        None => (
            element.bytes.display().into_owned(),
            element.bytes.is_binary(),
            false,
            false,
        ),
    }
}

impl KeyInspector {
    pub fn new(
        result: KeyValueResult,
        connection_id: i64,
        database_name: String,
        environment_type: Option<EnvironmentType>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("results.key_inspector.filter_placeholder"))
        });
        let subscriptions = vec![
            cx.subscribe(&filter_input, |this, _, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    this.refilter(cx);
                }
            }),
            cx.observe_global_in::<crate::i18n::Locale>(window, |this, window, cx| {
                this.filter_input.update(cx, |input, cx| {
                    input.set_placeholder(
                        t!("results.key_inspector.filter_placeholder"),
                        window,
                        cx,
                    )
                });
            }),
        ];
        let mut inspector = Self {
            connection_id,
            database_name,
            environment_type,
            result,
            loading: false,
            filter_input,
            visible: Vec::new(),
            selected: None,
            editor: None,
            show_stored: false,
            scroll_handle: UniformListScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        inspector.refilter(cx);
        inspector
    }

    #[cfg(test)]
    pub(super) fn result(&self) -> &KeyValueResult {
        &self.result
    }

    fn confirms_writes(&self) -> bool {
        self.environment_type
            .is_some_and(EnvironmentType::confirms_writes)
    }

    /// The texts an element's row matches the filter against and shows.
    fn row_texts(&self, index: usize) -> Option<(SharedString, SharedString)> {
        Some(match &self.result.value {
            RedisValue::List(items) => {
                let item = items.get(index)?;
                (index.to_string().into(), preview(&item.shown()))
            }
            RedisValue::Set(items) => {
                let item = items.get(index)?;
                (preview(&item.shown()), SharedString::default())
            }
            RedisValue::Hash(pairs) => {
                let (field, value) = pairs.get(index)?;
                (preview(&field.shown()), preview(&value.shown()))
            }
            RedisValue::ZSet(members) => {
                let (member, score) = members.get(index)?;
                (preview(&member.shown()), score.to_string().into())
            }
            RedisValue::Stream(entries) => {
                let entry = entries.get(index)?;
                (
                    entry.id.clone().into(),
                    preview(&stream_fields_text(&entry.fields)),
                )
            }
            RedisValue::Str(_) | RedisValue::None => return None,
        })
    }

    pub(super) fn refilter(&mut self, cx: &mut Context<Self>) {
        let filter = self.filter_input.read(cx).value().to_lowercase();
        let length = match &self.result.value {
            RedisValue::Str(_) | RedisValue::None => 0,
            value => value.len(),
        };
        self.visible = (0..length)
            .filter(|index| {
                filter.is_empty()
                    || self.row_texts(*index).is_some_and(|(first, second)| {
                        first.to_lowercase().contains(&filter)
                            || second.to_lowercase().contains(&filter)
                    })
            })
            .collect();
        cx.notify();
    }

    fn notify_error(window: &mut Window, cx: &mut App, message: impl Into<SharedString>) {
        window.push_notification((NotificationType::Error, message.into()), cx);
    }

    /// Read the key again from its first page, as after an edit.
    pub fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let db_service = DatabaseService::global(cx).clone();
        let connection_id = self.connection_id;
        let database_name = self.database_name.clone();
        let key = self.result.key.clone();
        self.loading = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let connection = db_service
                    .get_or_create_connection_by_id(connection_id, Some(&database_name))
                    .await?;
                connection.inspect_key(Some(&database_name), &key).await
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.loading = false;
                match result {
                    Ok(result) => {
                        this.result = result;
                        this.selected = None;
                        this.editor = None;
                        this.refilter(cx);
                    }
                    Err(error) => Self::notify_error(
                        window,
                        cx,
                        t!(
                            "results.key_inspector.read_failed",
                            error = format!("{error:#}")
                        ),
                    ),
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }

    pub(super) fn load_more(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(page) = self.result.next_page.clone() else {
            return;
        };
        if self.loading {
            return;
        }
        let db_service = DatabaseService::global(cx).clone();
        let connection_id = self.connection_id;
        let database_name = self.database_name.clone();
        let key = self.result.key.clone();
        let key_type = self.result.key_type;
        self.loading = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let connection = db_service
                    .get_or_create_connection_by_id(connection_id, Some(&database_name))
                    .await?;
                connection.read_key_page(&key, key_type, &page).await
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.loading = false;
                match result {
                    Ok(page) => {
                        this.result.value.append(page.value);
                        this.result.next_page = page.next_page;
                        this.refilter(cx);
                    }
                    Err(error) => Self::notify_error(
                        window,
                        cx,
                        t!(
                            "results.key_inspector.read_failed",
                            error = format!("{error:#}")
                        ),
                    ),
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }

    /// Apply `edit`, asking first where the environment confirms writes or
    /// the edit removes something, then read the key again.
    fn apply(&mut self, edit: KeyEdit, window: &mut Window, cx: &mut Context<Self>) {
        let destructive = matches!(edit, KeyEdit::Delete);
        if self.confirms_writes() || destructive {
            self.confirm(edit, window, cx);
        } else {
            self.run_edit(edit, window, cx);
        }
    }

    fn confirm(&mut self, edit: KeyEdit, window: &mut Window, cx: &mut Context<Self>) {
        let command = edit.command_text(&self.result.key);
        let (title, label): (SharedString, SharedString) = match &edit {
            KeyEdit::Delete => (
                t!(
                    "results.key_inspector.confirm_delete_title",
                    key = self.result.key
                )
                .into(),
                t!("results.key_inspector.delete_key").into(),
            ),
            _ => (
                t!("results.key_inspector.confirm_write_title").into(),
                t!("results.key_inspector.run").into(),
            ),
        };
        let environment_note: Option<SharedString> = self
            .environment_type
            .filter(|environment| environment.confirms_writes())
            .map(|environment| {
                t!(
                    "results.key_inspector.environment_note",
                    environment = environment
                )
                .into()
            });
        let this = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, cx| {
            let this = this.clone();
            let edit = edit.clone();
            dialog
                .title(title.clone())
                .child(
                    v_flex()
                        .gap_2()
                        .when_some(environment_note.clone(), |this, note| {
                            this.child(div().text_sm().child(note))
                        })
                        .child(
                            div()
                                .p_2()
                                .rounded(cx.theme().radius)
                                .bg(cx.theme().muted)
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_xs()
                                .whitespace_normal()
                                .child(SharedString::from(command.clone())),
                        ),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            DialogClose::new().child(
                                Button::new("key-edit-cancel")
                                    .label(t!("results.key_inspector.cancel"))
                                    .outline(),
                            ),
                        )
                        .child(
                            DialogAction::new().child(
                                Button::new("key-edit-confirm")
                                    .danger()
                                    .label(label.clone())
                                    .on_click(move |_, window, cx| {
                                        let edit = edit.clone();
                                        this.update(cx, |this, cx| this.run_edit(edit, window, cx))
                                            .log_err();
                                    }),
                            ),
                        ),
                )
        });
    }

    fn run_edit(&mut self, edit: KeyEdit, window: &mut Window, cx: &mut Context<Self>) {
        let db_service = DatabaseService::global(cx).clone();
        let connection_id = self.connection_id;
        let database_name = self.database_name.clone();
        let key = self.result.key.clone();
        self.loading = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let connection = db_service
                    .get_or_create_connection_by_id(connection_id, Some(&database_name))
                    .await?;
                connection.apply_key_edit(&key, &edit).await?;
                let shown_key = match &edit {
                    KeyEdit::Rename { new_key } => new_key.clone(),
                    _ => key.clone(),
                };
                let inspected = connection
                    .inspect_key(Some(&database_name), &shown_key)
                    .await?;
                anyhow::Ok((edit, inspected))
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.loading = false;
                match result {
                    Ok((edit, inspected)) => {
                        let changes_keys = matches!(edit, KeyEdit::Rename { .. } | KeyEdit::Delete)
                            || this.result.key_type == RedisType::None;
                        this.result = inspected;
                        this.selected = None;
                        this.editor = None;
                        this.refilter(cx);
                        if let KeyEdit::Rename { new_key } = edit {
                            cx.emit(KeyInspectorEvent::Renamed(new_key));
                        }
                        // The sidebar lists keys, so it follows a key made,
                        // renamed or deleted.
                        if changes_keys {
                            window.dispatch_action(
                                Box::new(crate::app::RefreshConnectionTree {
                                    connection_id: this.connection_id,
                                }),
                                cx,
                            );
                        }
                    }
                    Err(error) => Self::notify_error(
                        window,
                        cx,
                        t!(
                            "results.key_inspector.edit_failed",
                            error = format!("{error:#}")
                        ),
                    ),
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }

    fn open_ttl_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("results.key_ttl.seconds_placeholder"))
                .default_value(
                    self.result
                        .ttl
                        .map(|ttl| ttl.to_string())
                        .unwrap_or_default(),
                )
        });
        let this = cx.entity().downgrade();
        let key = self.result.key.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let input = input.clone();
            let this = this.clone();
            dialog
                .title(t!("results.key_ttl.title", key = key))
                .child(
                    v_flex()
                        .gap_2()
                        .child(t!("results.key_ttl.description"))
                        .child(Input::new(&input)),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            DialogClose::new().child(
                                Button::new("ttl-cancel")
                                    .label(t!("results.key_ttl.cancel"))
                                    .outline(),
                            ),
                        )
                        .child(
                            DialogAction::new().child(
                                Button::new("ttl-set")
                                    .primary()
                                    .label(t!("results.key_ttl.set"))
                                    .on_click(move |_, window, cx| {
                                        // EXPIRE deletes the key at once for zero or less.
                                        let seconds = input
                                            .read(cx)
                                            .value()
                                            .trim()
                                            .parse::<i64>()
                                            .ok()
                                            .filter(|seconds| *seconds > 0);
                                        let Some(seconds) = seconds else {
                                            window.push_notification(
                                                (
                                                    NotificationType::Error,
                                                    t!("results.key_ttl.invalid"),
                                                ),
                                                cx,
                                            );
                                            return;
                                        };
                                        this.update(cx, |this, cx| {
                                            this.set_ttl(Some(seconds), window, cx)
                                        })
                                        .log_err();
                                    }),
                            ),
                        ),
                )
        });
    }

    /// Set the key's TTL, or remove it with `None`, then show the key again.
    fn set_ttl(&mut self, ttl: Option<i64>, window: &mut Window, cx: &mut Context<Self>) {
        let db_service = DatabaseService::global(cx).clone();
        let connection_id = self.connection_id;
        let database_name = self.database_name.clone();
        let key = self.result.key.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let connection = db_service
                    .get_or_create_connection_by_id(connection_id, Some(&database_name))
                    .await?;
                connection.set_key_ttl(&key, ttl).await?;
                connection.inspect_key(Some(&database_name), &key).await
            }
            .await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(inspected) => {
                    // Only the TTL changed, so the pages read so far stay.
                    this.result.ttl = inspected.ttl;
                    cx.notify();
                }
                Err(error) => Self::notify_error(
                    window,
                    cx,
                    t!(
                        "results.key_ttl.change_failed",
                        error = format!("{error:#}")
                    ),
                ),
            })
            .log_err();
        })
        .detach();
    }

    fn open_rename_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).default_value(self.result.key.clone()));
        let this = cx.entity().downgrade();
        let key = self.result.key.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let input = input.clone();
            let this = this.clone();
            let key = key.clone();
            dialog
                .title(t!("results.key_inspector.rename_title", key = key))
                .child(Input::new(&input))
                .footer(
                    DialogFooter::new()
                        .child(
                            DialogClose::new().child(
                                Button::new("rename-cancel")
                                    .label(t!("results.key_inspector.cancel"))
                                    .outline(),
                            ),
                        )
                        .child(
                            DialogAction::new().child(
                                Button::new("rename-confirm")
                                    .primary()
                                    .label(t!("results.key_inspector.rename"))
                                    .on_click(move |_, window, cx| {
                                        let new_key = input.read(cx).value().to_string();
                                        if new_key.is_empty() || new_key == key {
                                            return;
                                        }
                                        this.update(cx, |this, cx| {
                                            this.apply(KeyEdit::Rename { new_key }, window, cx)
                                        })
                                        .log_err();
                                    }),
                            ),
                        ),
                )
        });
    }

    /// Open the side panel on element `target`.
    pub(super) fn open_editor(
        &mut self,
        target: EditTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let element = |index: usize| -> Option<(Option<RedisElement>, RedisElement, Option<f64>)> {
            Some(match &self.result.value {
                RedisValue::List(items) => (None, items.get(index)?.clone(), None),
                RedisValue::Set(items) => (None, items.get(index)?.clone(), None),
                RedisValue::Hash(pairs) => {
                    let (field, value) = pairs.get(index)?;
                    (Some(field.clone()), value.clone(), None)
                }
                RedisValue::ZSet(members) => {
                    let (member, score) = members.get(index)?;
                    (None, member.clone(), Some(*score))
                }
                RedisValue::Stream(entries) => {
                    let entry = entries.get(index)?;
                    let text = entry
                        .fields
                        .iter()
                        .map(|(field, value)| format!("{}={}", field.shown(), value.shown()))
                        .collect::<Vec<_>>()
                        .join("\n");
                    (None, RedisElement::plain(text), None)
                }
                RedisValue::Str(element) => (None, element.clone(), None),
                RedisValue::None => return None,
            })
        };
        let existing = match target {
            EditTarget::Existing(index) => element(index),
            EditTarget::New => None,
        };
        let key_type = self.result.key_type;
        let (name_text, name_binary) = match &existing {
            Some((Some(field), _, _)) => {
                (field.bytes.display().into_owned(), field.bytes.is_binary())
            }
            _ => (String::new(), false),
        };
        let (value_text, value_binary, value_json, read_only) = match &existing {
            Some((_, value, _)) => editable_text(value),
            None => (String::new(), false, false, false),
        };
        let has_name = key_type == RedisType::Hash;
        let name = has_name.then(|| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(t!("results.key_inspector.field"))
                    .default_value(name_text.clone())
            })
        });
        let score = (key_type == RedisType::ZSet).then(|| {
            let score = existing
                .as_ref()
                .and_then(|(_, _, score)| *score)
                .map(|score| score.to_string())
                .unwrap_or_default();
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(t!("results.key_inspector.score"))
                    .default_value(score)
            })
        });
        let value = cx.new(|cx| {
            let editor = EditorState::new(window, cx).soft_wrap(true);
            if value_json || key_type == RedisType::Json {
                editor.language("json").default_value(value_text.clone())
            } else {
                editor.default_value(value_text.clone())
            }
        });
        self.selected = match target {
            EditTarget::Existing(index) => Some(index),
            EditTarget::New => None,
        };
        self.editor = Some(ElementEditor {
            target,
            name,
            value,
            score,
            name_binary,
            value_binary,
            value_json,
            read_only: read_only
                || (key_type == RedisType::Stream && target != EditTarget::New)
                || (key_type == RedisType::String && self.result.next_page.is_some()),
        });
        cx.notify();
    }

    /// The edit the side panel's inputs describe. `head` places a new list
    /// element first rather than last.
    fn editor_edit(&self, head: bool, cx: &App) -> Result<KeyEdit, SharedString> {
        let Some(editor) = &self.editor else {
            return Err(SharedString::default());
        };
        let value_text = editor.value.read(cx).text().to_string();
        let bytes = |text: &str, binary: bool| -> Result<RedisBytes, SharedString> {
            RedisBytes::from_edited(text, binary)
                .ok_or_else(|| t!("results.key_inspector.not_hex").into())
        };
        let value = if editor.value_json || self.result.key_type == RedisType::Json {
            let parsed: serde_json::Value = serde_json::from_str(&value_text).map_err(|error| {
                SharedString::from(t!("results.key_inspector.invalid_json", error = error))
            })?;
            RedisBytes::from(parsed.to_string())
        } else {
            bytes(&value_text, editor.value_binary)?
        };
        let name = |editor: &ElementEditor| -> Result<RedisBytes, SharedString> {
            let text = editor
                .name
                .as_ref()
                .map(|name| name.read(cx).value().to_string())
                .unwrap_or_default();
            bytes(&text, editor.name_binary)
        };
        let score = |editor: &ElementEditor| -> Result<f64, SharedString> {
            editor
                .score
                .as_ref()
                .map(|score| score.read(cx).value().trim().to_string())
                .unwrap_or_default()
                .parse::<f64>()
                .ok()
                .filter(|score| !score.is_nan())
                .ok_or_else(|| t!("results.key_inspector.invalid_score").into())
        };
        let existing = match editor.target {
            EditTarget::Existing(index) => Some(index),
            EditTarget::New => None,
        };
        Ok(match (&self.result.value, existing) {
            (RedisValue::Str(_), _) if self.result.key_type == RedisType::Json => {
                KeyEdit::SetJson {
                    value: String::from_utf8_lossy(&value.0).into_owned(),
                }
            }
            (RedisValue::Str(_), _) => KeyEdit::SetString {
                value,
                only_new: false,
            },
            (RedisValue::Hash(pairs), Some(index)) => {
                let (old_field, _) = pairs.get(index).ok_or_else(SharedString::default)?;
                KeyEdit::HashReplace {
                    old_field: old_field.bytes.clone(),
                    field: name(editor)?,
                    value,
                }
            }
            (RedisValue::Hash(_), None) => KeyEdit::HashSet {
                field: name(editor)?,
                value,
            },
            (RedisValue::List(_), Some(index)) => KeyEdit::ListSet {
                index: index as i64,
                value,
            },
            (RedisValue::List(_), None) => KeyEdit::ListPush { value, head },
            (RedisValue::Set(items), Some(index)) => KeyEdit::SetReplace {
                old: items
                    .get(index)
                    .ok_or_else(SharedString::default)?
                    .bytes
                    .clone(),
                member: value,
            },
            (RedisValue::Set(_), None) => KeyEdit::SetAdd { member: value },
            (RedisValue::ZSet(members), Some(index)) => KeyEdit::ZSetReplace {
                old: members
                    .get(index)
                    .ok_or_else(SharedString::default)?
                    .0
                    .bytes
                    .clone(),
                member: value,
                score: score(editor)?,
            },
            (RedisValue::ZSet(_), None) => KeyEdit::ZSetAdd {
                member: value,
                score: score(editor)?,
            },
            (RedisValue::Stream(_), _) => {
                let fields = value_text
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .map(|line| {
                        let (field, value) = line.split_once('=').ok_or_else(|| {
                            SharedString::from(t!("results.key_inspector.stream_line", line = line))
                        })?;
                        Ok((RedisBytes::from(field.trim()), RedisBytes::from(value)))
                    })
                    .collect::<Result<Vec<_>, SharedString>>()?;
                if fields.is_empty() {
                    return Err(t!("results.key_inspector.stream_empty").into());
                }
                KeyEdit::StreamAdd { fields }
            }
            (RedisValue::None, _) => return Err(SharedString::default()),
        })
    }

    pub(super) fn save_editor(&mut self, head: bool, window: &mut Window, cx: &mut Context<Self>) {
        match self.editor_edit(head, cx) {
            Ok(edit) => self.apply(edit, window, cx),
            Err(message) if message.is_empty() => {}
            Err(message) => window.push_notification((NotificationType::Error, message), cx),
        }
    }

    /// The edit that removes the selected element.
    fn remove_edit(&self, index: usize) -> Option<KeyEdit> {
        Some(match &self.result.value {
            RedisValue::List(items) => KeyEdit::ListRemove {
                index: index as i64,
                value: items.get(index)?.bytes.clone(),
            },
            RedisValue::Set(items) => KeyEdit::SetRemove {
                member: items.get(index)?.bytes.clone(),
            },
            RedisValue::Hash(pairs) => KeyEdit::HashDelete {
                field: pairs.get(index)?.0.bytes.clone(),
            },
            RedisValue::ZSet(members) => KeyEdit::ZSetRemove {
                member: members.get(index)?.0.bytes.clone(),
            },
            RedisValue::Stream(entries) => KeyEdit::StreamDelete {
                id: entries.get(index)?.id.clone(),
            },
            RedisValue::Str(_) | RedisValue::None => return None,
        })
    }

    fn copy_editor_value(&self, cx: &mut App) {
        if let Some(editor) = &self.editor {
            cx.write_to_clipboard(ClipboardItem::new_string(
                editor.value.read(cx).text().to_string(),
            ));
        }
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let badge = |label: SharedString, value: String| {
            h_flex()
                .gap_1()
                .items_center()
                .child(div().text_color(muted).child(label))
                .child(SharedString::from(value))
        };
        let result = &self.result;
        let ttl_value = match result.ttl {
            Some(seconds) => format!("{seconds}s"),
            None => t!("results.key_value.ttl_none").into_owned(),
        };
        let decoded_label = match &result.value {
            RedisValue::Str(element) => element.decoded.as_ref().map(|decoded| decoded.label()),
            _ => None,
        };
        let exists = result.key_type != RedisType::None;
        let loaded = match &result.value {
            RedisValue::Str(_) | RedisValue::None => None,
            value => Some(value.len()),
        };
        let count_text = match (loaded, result.length) {
            (Some(loaded), Some(total)) if result.next_page.is_some() => Some(
                t!(
                    "results.key_inspector.loaded_of",
                    loaded = loaded,
                    total = total
                )
                .into_owned(),
            ),
            (Some(_), Some(total)) => Some(total.to_string()),
            (Some(loaded), None) => Some(loaded.to_string()),
            (None, Some(bytes)) if result.key_type == RedisType::String => {
                Some(blanco_core::binary::format_size(bytes as usize))
            }
            _ => None,
        };
        let ttl = result.ttl;
        h_flex()
            .gap_4()
            .items_center()
            .flex_wrap()
            .px_3()
            .py(px(6.))
            .border_b_1()
            .border_color(cx.theme().border)
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(px(12.))
            .child(badge(
                t!("results.key_value.type_badge").into(),
                result.type_name.clone(),
            ))
            .child(badge(t!("results.key_value.ttl_badge").into(), ttl_value))
            .when_some(count_text, |this, count| {
                this.child(badge(t!("results.key_inspector.size_badge").into(), count))
            })
            .when_some(result.encoding.clone(), |this, encoding| {
                this.child(badge(
                    t!("results.key_inspector.encoding_badge").into(),
                    encoding,
                ))
            })
            .when_some(result.memory_bytes, |this, bytes| {
                this.child(badge(
                    t!("results.key_inspector.memory_badge").into(),
                    blanco_core::binary::format_size(bytes as usize),
                ))
            })
            .when_some(decoded_label, |this, label| {
                this.child(badge(
                    t!("results.key_inspector.decoded_badge").into(),
                    label,
                ))
            })
            .child(div().flex_1())
            .child(
                Button::new("key-reload")
                    .ghost()
                    .xsmall()
                    .label(t!("results.key_inspector.reload"))
                    .disabled(self.loading)
                    .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx))),
            )
            .when(exists, |this| {
                this.child(
                    Button::new("key-set-ttl")
                        .ghost()
                        .xsmall()
                        .label(t!("results.key_value.set_ttl"))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.open_ttl_dialog(window, cx)),
                        ),
                )
                .when(ttl.is_some(), |this| {
                    this.child(
                        Button::new("key-remove-ttl")
                            .ghost()
                            .xsmall()
                            .label(t!("results.key_value.remove_ttl"))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.set_ttl(None, window, cx)),
                            ),
                    )
                })
                .child(
                    Button::new("key-rename")
                        .ghost()
                        .xsmall()
                        .label(t!("results.key_inspector.rename_menu"))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.open_rename_dialog(window, cx)),
                        ),
                )
                .child(
                    Button::new("key-delete")
                        .ghost()
                        .xsmall()
                        .label(t!("results.key_inspector.delete_key"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.apply(KeyEdit::Delete, window, cx)
                        })),
                )
            })
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let selected_background = cx.theme().list_active;
        let hover_background = cx.theme().list_hover;
        let two_columns = !matches!(self.result.value, RedisValue::Set(_));
        let narrow_first = matches!(
            self.result.value,
            RedisValue::List(_) | RedisValue::Stream(_)
        );
        range
            .filter_map(|position| {
                let index = *self.visible.get(position)?;
                let (first, second) = self.row_texts(index)?;
                let selected = self.selected == Some(index);
                Some(
                    h_flex()
                        .id(("key-row", index))
                        .h(px(26.))
                        .gap_3()
                        .px_3()
                        .border_b_1()
                        .border_color(border)
                        .overflow_hidden()
                        .when(selected, |this| this.bg(selected_background))
                        .hover(move |this| this.bg(hover_background))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_editor(EditTarget::Existing(index), window, cx)
                        }))
                        .child(
                            div()
                                .when(two_columns, |this| {
                                    this.flex_none()
                                        .w(px(if narrow_first { 160. } else { 240. }))
                                        .text_color(muted)
                                })
                                .when(!two_columns, |this| this.flex_1())
                                .truncate()
                                .child(first),
                        )
                        .when(two_columns, |this| {
                            this.child(div().flex_1().min_w_0().truncate().child(second))
                        })
                        .into_any_element(),
                )
            })
            .collect()
    }

    fn render_string(&self, element: &RedisElement, cx: &mut Context<Self>) -> impl IntoElement {
        let text: SharedString = if self.show_stored {
            element.bytes.display().into_owned().into()
        } else {
            element.shown().into_owned().into()
        };
        let partial = self.result.next_page.is_some();
        let has_decoded = element.decoded.is_some();
        let show_stored = self.show_stored;
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new("key-string-edit")
                            .xsmall()
                            .outline()
                            .label(t!("results.key_inspector.edit_value"))
                            .disabled(partial)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_editor(EditTarget::Existing(0), window, cx)
                            })),
                    )
                    .when(has_decoded, |this| {
                        this.child(
                            Button::new("key-string-stored")
                                .xsmall()
                                .ghost()
                                .label(if show_stored {
                                    t!("results.key_inspector.show_decoded")
                                } else {
                                    t!("results.key_inspector.show_stored")
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_stored = !this.show_stored;
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        Button::new("key-string-copy")
                            .xsmall()
                            .ghost()
                            .label(t!("results.key_inspector.copy"))
                            .on_click({
                                let text = text.clone();
                                move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        text.to_string(),
                                    ))
                                }
                            }),
                    )
                    .when(partial, |this| {
                        this.child(
                            Button::new("key-string-more")
                                .xsmall()
                                .ghost()
                                .label(t!("results.key_inspector.load_more"))
                                .disabled(self.loading)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.load_more(window, cx)),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(t!("results.key_inspector.partial_string")),
                        )
                    }),
            )
            .child(
                div()
                    .id("key-string-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_3()
                    .py_2()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_sm()
                    .whitespace_normal()
                    .child(text),
            )
    }

    fn render_collection(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.visible.len();
        let has_more = self.result.next_page.is_some();
        let add_label = match self.result.key_type {
            RedisType::Hash => t!("results.key_inspector.add_field"),
            RedisType::Stream => t!("results.key_inspector.add_entry"),
            RedisType::List => t!("results.key_inspector.add_element"),
            _ => t!("results.key_inspector.add_member"),
        };
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .w(px(240.))
                            .child(Input::new(&self.filter_input).xsmall()),
                    )
                    .child(
                        Button::new("key-add")
                            .xsmall()
                            .outline()
                            .label(add_label)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_editor(EditTarget::New, window, cx)
                            })),
                    )
                    .when(has_more, |this| {
                        this.child(
                            Button::new("key-load-more")
                                .xsmall()
                                .ghost()
                                .label(t!("results.key_inspector.load_more"))
                                .disabled(self.loading)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.load_more(window, cx)),
                                ),
                        )
                        .when(
                            !self.filter_input.read(cx).value().is_empty(),
                            |this| {
                                this.child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(t!("results.key_inspector.filter_loaded_only")),
                                )
                            },
                        )
                    }),
            )
            .child(
                div().flex_1().min_h_0().child(
                    uniform_list(
                        "key-value-rows",
                        count,
                        cx.processor(|this, range: Range<usize>, _, cx| {
                            this.render_rows(range, cx)
                        }),
                    )
                    .track_scroll(&self.scroll_handle)
                    .size_full()
                    .text_sm()
                    .font_family(cx.theme().mono_font_family.clone()),
                ),
            )
    }

    fn render_editor(&self, editor: &ElementEditor, cx: &mut Context<Self>) -> impl IntoElement {
        let key_type = self.result.key_type;
        let is_new = editor.target == EditTarget::New;
        let read_only = editor.read_only;
        let removable = !is_new && key_type.is_collection();
        let value_label = match key_type {
            RedisType::Hash | RedisType::List | RedisType::String | RedisType::Json => {
                t!("results.key_inspector.value")
            }
            RedisType::Stream => t!("results.key_inspector.stream_fields"),
            _ => t!("results.key_inspector.member"),
        };
        let selected = self.selected;
        v_flex()
            .w(px(380.))
            .h_full()
            .flex_none()
            .gap_2()
            .p_3()
            .border_l_1()
            .border_color(cx.theme().border)
            .when_some(editor.name.clone(), |this, name| {
                this.child(div().text_xs().child(t!("results.key_inspector.field")))
                    .child(Input::new(&name).xsmall())
            })
            .child(div().text_xs().child(value_label))
            .child(
                Editor::new(&editor.value)
                    .readonly(read_only)
                    .flex_1()
                    .min_h_0()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_size(px(12.)),
            )
            .when(editor.value_binary, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t!("results.key_inspector.binary_note")),
                )
            })
            .when(read_only && key_type != RedisType::Stream, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t!("results.key_inspector.read_only_note")),
                )
            })
            .when(is_new && key_type == RedisType::Stream, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t!("results.key_inspector.stream_note")),
                )
            })
            .when_some(editor.score.clone(), |this, score| {
                this.child(div().text_xs().child(t!("results.key_inspector.score")))
                    .child(Input::new(&score).xsmall())
            })
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .when(
                        !read_only && !(is_new && key_type == RedisType::List),
                        |this| {
                            this.child(
                                Button::new("key-element-save")
                                    .xsmall()
                                    .primary()
                                    .label(if is_new {
                                        t!("results.key_inspector.add")
                                    } else {
                                        t!("results.key_inspector.save")
                                    })
                                    .disabled(self.loading)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_editor(false, window, cx)
                                    })),
                            )
                        },
                    )
                    .when(is_new && key_type == RedisType::List, |this| {
                        this.child(
                            Button::new("key-element-push-head")
                                .xsmall()
                                .primary()
                                .label(t!("results.key_inspector.add_first"))
                                .disabled(self.loading)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_editor(true, window, cx)
                                })),
                        )
                        .child(
                            Button::new("key-element-push-tail")
                                .xsmall()
                                .primary()
                                .label(t!("results.key_inspector.add_last"))
                                .disabled(self.loading)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_editor(false, window, cx)
                                })),
                        )
                    })
                    .when(removable, |this| {
                        this.child(
                            Button::new("key-element-remove")
                                .xsmall()
                                .danger()
                                .label(t!("results.key_inspector.remove"))
                                .disabled(self.loading)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if let Some(edit) =
                                        selected.and_then(|index| this.remove_edit(index))
                                    {
                                        this.apply(edit, window, cx);
                                    }
                                })),
                        )
                    })
                    .child(
                        Button::new("key-element-copy")
                            .xsmall()
                            .ghost()
                            .label(t!("results.key_inspector.copy"))
                            .on_click(cx.listener(|this, _, _, cx| this.copy_editor_value(cx))),
                    )
                    .child(
                        Button::new("key-element-close")
                            .xsmall()
                            .ghost()
                            .label(t!("results.key_inspector.close"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.editor = None;
                                this.selected = None;
                                cx.notify();
                            })),
                    ),
            )
    }
}

impl Render for KeyInspector {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &self.result.value {
            RedisValue::Str(element) => {
                let element = element.clone();
                self.render_string(&element, cx).into_any_element()
            }
            RedisValue::None => {
                let message = match self.result.key_type {
                    RedisType::None => t!("results.key_value.missing_key").into_owned(),
                    _ => t!(
                        "results.key_inspector.unsupported_type",
                        type_name = self.result.type_name
                    )
                    .into_owned(),
                };
                div()
                    .px_3()
                    .py_2()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(message)
                    .into_any_element()
            }
            _ => self.render_collection(cx).into_any_element(),
        };
        let editor = self
            .editor
            .as_ref()
            .map(|editor| self.render_editor(editor, cx).into_any_element());
        v_flex().size_full().child(self.render_header(cx)).child(
            h_flex()
                .flex_1()
                .min_h_0()
                .items_start()
                .child(div().flex_1().min_w_0().h_full().child(body))
                .children(editor),
        )
    }
}
