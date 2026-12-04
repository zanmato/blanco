use blanco_ui::IconName;
use database::DatabaseType;
use gpui::{
    App, AppContext as _, Context, Entity, Focusable, IntoElement, ParentElement, Render,
    SharedString, Styled, Subscription, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme, Disableable as _, Icon, Sizable,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Editor, EditorState, Input, InputEvent, InputState, TabSize},
    popover::Popover,
    v_flex,
};
use std::rc::Rc;

use crate::script_completion::ScriptCompletionProvider;

use crate::app_settings::AppSettings;
use crate::result_ext::ResultExt;
use crate::snippets_panel::RefreshSnippets;
use app_database::{AppDatabase, EditorKind, SnippetData};

pub struct SnippetEditor {
    pub snippet_id: Option<i64>,
    pub name: String,
    pub kind: EditorKind,
    /// The word that offers the snippet in completion, optional.
    pub trigger: Option<String>,
    /// The database types whose tabs offer the trigger, every one when empty.
    pub trigger_database_types: Vec<DatabaseType>,
    trigger_popover_open: bool,
    /// The trigger popover's word, applied by Set trigger.
    pub trigger_input: Entity<InputState>,
    /// Whether the popover limits the trigger to `draft_database_types`.
    draft_limited: bool,
    draft_database_types: Vec<DatabaseType>,
    pub editor: Entity<EditorState>,
    _subscriptions: Vec<Subscription>,
}

/// What is wrong with a trigger word, if anything. Completion opens on a
/// letter or `_` and narrows as the word goes on, so a trigger starts with
/// one, Unicode letters included.
fn trigger_problem(word: &str) -> Option<TriggerProblem> {
    let mut chars = word.chars();
    let first = chars.next()?;
    if word.chars().any(char::is_whitespace) {
        return Some(TriggerProblem::Spaces);
    }
    let valid = (first.is_alphabetic() || first == '_')
        && chars.all(crate::snippet_completion::is_trigger_character);
    (!valid).then_some(TriggerProblem::Characters)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriggerProblem {
    Spaces,
    Characters,
}

/// The database types a trigger can be limited to: those whose tabs offer
/// snippets of `kind`. Query snippets complete in SQL tabs only.
pub(crate) fn trigger_database_type_choices(kind: EditorKind) -> Vec<DatabaseType> {
    DatabaseType::ALL
        .into_iter()
        .filter(|database_type| kind == EditorKind::Script || database_type.supports_sql())
        .collect()
}

impl SnippetEditor {
    pub fn new(kind: EditorKind, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let trigger_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("editor.snippet.trigger_placeholder"))
        });
        let editor = Self::build_editor(kind, window, cx);
        let locale_subscription = crate::i18n::placeholder_follows_locale(
            &trigger_input,
            "editor.snippet.trigger_placeholder",
            window,
            cx,
        );
        // The popover checks the word and previews it as it is typed, and
        // Enter sets it.
        let input_subscription = cx.subscribe_in(
            &trigger_input,
            window,
            |this, _input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.apply_trigger(window, cx),
                _ => {}
            },
        );

        Self {
            snippet_id: None,
            name: String::new(),
            kind,
            trigger: None,
            trigger_database_types: Vec::new(),
            trigger_popover_open: false,
            trigger_input,
            draft_limited: false,
            draft_database_types: Vec::new(),
            editor,
            _subscriptions: vec![locale_subscription, input_subscription],
        }
    }

    /// The highlighter language is fixed when an `EditorState` is built, so
    /// switching a snippet between SQL and JavaScript means building a new one.
    fn build_editor(
        kind: EditorKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<EditorState> {
        cx.new(|cx| {
            let editor_settings = &AppSettings::global(cx).settings.editor;
            let folding = editor_settings.folding;
            let tab_size = editor_settings.tab_size;
            let hard_tabs = editor_settings.hard_tabs;
            let mut editor = EditorState::new(window, cx)
                .language(kind.standalone_language().to_string())
                .line_number(true)
                .folding(folding)
                .tab_size(TabSize {
                    tab_size: tab_size as usize,
                    hard_tabs,
                })
                .soft_wrap(true);
            editor.lsp_mut().completion_menu.accept_keys =
                crate::settings::completion_accept_keys(cx);

            if kind == EditorKind::Script {
                // A snippet has no connection behind it, so the completions
                // describe the `db` API in its general form.
                let completion_provider: Rc<dyn gpui_component::input::CompletionProvider> =
                    Rc::new(ScriptCompletionProvider::for_snippet());
                editor.lsp_mut().completion_provider = Some(completion_provider);
            }

            editor
        })
    }

    /// Switch the snippet between SQL and JavaScript, carrying its text over.
    pub fn set_kind(&mut self, kind: EditorKind, window: &mut Window, cx: &mut Context<Self>) {
        if self.kind == kind {
            return;
        }
        let content = self.editor.read(cx).text().to_string();
        self.kind = kind;
        self.editor = Self::build_editor(kind, window, cx);
        self.editor.update(cx, |editor, cx| {
            editor.replace(&content, window, cx);
        });
        cx.notify();
    }

    pub fn load_snippet(
        &mut self,
        snippet: SnippetData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.snippet_id = snippet.id;
        self.name = snippet.name.clone();
        self.set_kind(snippet.kind, window, cx);

        self.trigger = snippet.trigger.clone();
        self.trigger_database_types = snippet.trigger_database_types.clone();
        self.trigger_popover_open = false;

        // Update editor content
        self.editor.update(cx, |editor, cx| {
            editor.replace(&snippet.content, window, cx);
        });

        cx.notify();
    }

    /// Take the snippet's new name after it was renamed in the sidebar.
    pub fn set_name(&mut self, name: &str, cx: &mut Context<Self>) {
        self.name = name.to_string();
        cx.notify();
    }

    /// Save the snippet's text, kind and trigger. Its name and its place in
    /// the sidebar belong to the sidebar, which renames and moves it.
    pub fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let content = self.editor.read(cx).text().to_string();
        let trigger = self.trigger.clone();
        let trigger_database_types = self.trigger_database_types.clone();
        let kind = self.kind;
        let snippet_id = self.snippet_id;
        let name = match self.name.trim() {
            "" => self.get_title(),
            name => name.to_string(),
        };

        let app_database = AppDatabase::global(cx).clone();
        let save = gpui_tokio::Tokio::spawn_result(cx, async move {
            match snippet_id {
                Some(id) => {
                    app_database
                        .update_snippet_body(
                            id,
                            &content,
                            kind,
                            trigger.as_deref(),
                            &trigger_database_types,
                        )
                        .await?;
                    Ok(id)
                }
                // A snippet that was never stored goes to the top level.
                None => Ok(app_database
                    .save_snippet(&SnippetData {
                        id: None,
                        name,
                        content,
                        kind,
                        parent_id: None,
                        is_group: false,
                        position: 0,
                        trigger,
                        trigger_database_types,
                    })
                    .await?),
            }
        });
        cx.spawn_in(window, async move |weak_handle, cx| {
            let Some(id) = save.await.log_err() else {
                return;
            };
            weak_handle
                .update_in(cx, |editor, window, cx| {
                    editor.snippet_id = Some(id);
                    editor.refresh_snippets(window, cx);
                })
                .log_err();
        })
        .detach();
    }

    /// Open or close the trigger popover. Opening starts it from the trigger
    /// the snippet has.
    fn set_trigger_popover_open(
        &mut self,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if open && !self.trigger_popover_open {
            let word = self.trigger.clone().unwrap_or_default();
            self.trigger_input.update(cx, |input, cx| {
                input.set_value(word, window, cx);
            });
            self.draft_limited = !self.trigger_database_types.is_empty();
            self.draft_database_types = self.trigger_database_types.clone();
        }
        self.trigger_popover_open = open;
        cx.notify();
    }

    /// The word typed in the popover, and whether it can be set.
    fn draft_trigger(&self, cx: &App) -> (String, bool) {
        let word = self.trigger_input.read(cx).value().trim().to_string();
        let valid = !word.is_empty()
            && trigger_problem(&word).is_none()
            && (!self.draft_limited || !self.draft_database_types.is_empty());
        (word, valid)
    }

    /// Set the trigger the popover holds and close it.
    fn apply_trigger(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (word, valid) = self.draft_trigger(cx);
        if !valid {
            return;
        }
        let database_types = if self.draft_limited {
            // In the order the choices are shown, whatever order they were picked in.
            trigger_database_type_choices(self.kind)
                .into_iter()
                .filter(|database_type| self.draft_database_types.contains(database_type))
                .collect()
        } else {
            Vec::new()
        };
        self.store_trigger(Some(word), database_types, window, cx);
        self.set_trigger_popover_open(false, window, cx);
    }

    /// Take a new trigger. A snippet that is already stored keeps it at once,
    /// as a rename in the sidebar does, so the sidebar and completion see it
    /// without a Save. One never stored gets it with its first Save.
    fn store_trigger(
        &mut self,
        trigger: Option<String>,
        database_types: Vec<DatabaseType>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.trigger = trigger.clone();
        self.trigger_database_types = database_types.clone();
        cx.notify();
        let Some(id) = self.snippet_id else {
            return;
        };
        let app_database = AppDatabase::global(cx).clone();
        let store = gpui_tokio::Tokio::spawn_result(cx, async move {
            app_database
                .update_snippet_trigger(id, trigger.as_deref(), &database_types)
                .await?;
            anyhow::Ok(())
        });
        cx.spawn_in(window, async move |this, cx| {
            if store.await.log_err().is_some() {
                this.update_in(cx, |editor, window, cx| editor.refresh_snippets(window, cx))
                    .log_err();
            }
        })
        .detach();
    }

    /// Have the sidebar and completion read the snippets again. Dispatched
    /// from the code editor rather than through `App`, which follows the
    /// window's focus: after the trigger popover closes, nothing may have it,
    /// and the action would never reach the app view that handles it.
    fn refresh_snippets(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .focus_handle(cx)
            .dispatch_action(&RefreshSnippets, window, cx);
    }

    fn toggle_draft_database_type(&mut self, database_type: DatabaseType, cx: &mut Context<Self>) {
        if let Some(position) = self
            .draft_database_types
            .iter()
            .position(|chosen| *chosen == database_type)
        {
            self.draft_database_types.remove(position);
        } else {
            self.draft_database_types.push(database_type);
        }
        cx.notify();
    }

    /// The footer's trigger control: Add trigger, or the trigger itself with
    /// the database types it is limited to, which opens the same popover,
    /// where it can be changed or removed.
    fn render_trigger_control(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let warning = cx.theme().warning;
        let muted = cx.theme().muted_foreground;
        let trigger_button = match &self.trigger {
            None => Button::new("snippet-add-trigger").small().outline().child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(Icon::new(IconName::Zap).text_color(warning))
                    .child(SharedString::from(t!("editor.snippet.add_trigger"))),
            ),
            Some(word) => Button::new("snippet-edit-trigger")
                .small()
                .outline()
                .tooltip(t!("editor.snippet.edit_trigger"))
                .child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .child(Icon::new(IconName::Zap).text_color(warning))
                        .child(
                            div()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(warning)
                                .child(SharedString::from(word.clone())),
                        )
                        .children(self.trigger_database_types.iter().map(|database_type| {
                            Icon::new(crate::connections::connection_type_icon(*database_type))
                                .xsmall()
                                .text_color(muted)
                        })),
                ),
        };
        let editor = cx.entity().downgrade();
        let popover = Popover::new("snippet-trigger-popover")
            .anchor(gpui::Anchor::BottomRight)
            .offset(px(4.))
            .open(self.trigger_popover_open)
            .track_focus(&self.trigger_input.focus_handle(cx))
            .on_open_change({
                let editor = editor.clone();
                move |open, window, cx| {
                    editor
                        .update(cx, |editor, cx| {
                            editor.set_trigger_popover_open(*open, window, cx)
                        })
                        .log_err();
                }
            })
            .trigger(trigger_button)
            .content(move |_state, _window, cx| match editor.upgrade() {
                Some(editor) => editor.update(cx, |editor, cx| {
                    editor.render_trigger_popover(cx).into_any_element()
                }),
                None => div().into_any_element(),
            });

        popover
    }

    fn render_trigger_popover(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, warning, danger) = (theme.muted_foreground, theme.warning, theme.danger);
        let mono = theme.mono_font_family.clone();
        let preview_background = theme.secondary;
        let (word, valid) = self.draft_trigger(cx);
        let taken_by = if word.is_empty() {
            None
        } else {
            crate::snippet_completion::SnippetTriggers::all(cx)
                .into_iter()
                .find(|snippet| {
                    snippet.id != self.snippet_id
                        && snippet
                            .trigger
                            .as_deref()
                            .is_some_and(|other| other.to_lowercase() == word.to_lowercase())
                })
                .map(|snippet| snippet.name)
        };
        let (hint, hint_color): (SharedString, _) = match trigger_problem(&word) {
            Some(TriggerProblem::Spaces) => {
                (t!("editor.snippet.trigger_single_word").into(), danger)
            }
            Some(TriggerProblem::Characters) => {
                (t!("editor.snippet.trigger_characters").into(), danger)
            }
            None => match taken_by {
                Some(name) => (
                    t!("editor.snippet.trigger_taken", name = name).into(),
                    warning,
                ),
                None => (t!("editor.snippet.trigger_hint").into(), muted),
            },
        };
        let explanation = match self.kind {
            EditorKind::Query => t!("editor.snippet.trigger_explanation_query"),
            EditorKind::Script => t!("editor.snippet.trigger_explanation_script"),
        };
        let scope_button = |id: &'static str, label: SharedString, limited: bool| {
            Button::new(id)
                .small()
                .label(label)
                .map(|button| {
                    if self.draft_limited == limited {
                        button.primary()
                    } else {
                        button.outline()
                    }
                })
                .on_click(cx.listener(move |this, _, _window, cx| {
                    this.draft_limited = limited;
                    cx.notify();
                }))
        };
        let preview_word: SharedString = if word.is_empty() {
            t!("editor.snippet.trigger_placeholder").into()
        } else {
            word.into()
        };
        let preview_name: SharedString = self.get_title().into();

        v_flex()
            .w(px(400.))
            .p_1()
            .gap_3()
            .text_sm()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(Icon::new(IconName::Zap).text_color(warning))
                            .child(SharedString::from(t!("editor.snippet.trigger_title"))),
                    )
                    .child(
                        div()
                            .text_color(muted)
                            .child(SharedString::from(explanation)),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .child(SharedString::from(t!("editor.snippet.trigger_label"))),
                    )
                    .child(Input::new(&self.trigger_input).small())
                    .child(div().text_xs().text_color(hint_color).child(hint)),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .child(SharedString::from(t!("editor.snippet.works_in"))),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(scope_button(
                                "trigger-everywhere",
                                t!("editor.snippet.works_in_all").into(),
                                false,
                            ))
                            .child(scope_button(
                                "trigger-limited",
                                t!("editor.snippet.works_in_chosen").into(),
                                true,
                            )),
                    )
                    .when(self.draft_limited, |this| {
                        this.child(h_flex().flex_wrap().gap_1().children(
                            trigger_database_type_choices(self.kind).into_iter().map(
                                |database_type| {
                                    let chosen = self.draft_database_types.contains(&database_type);
                                    Button::new(("trigger-database-type", database_type.index()))
                                        .xsmall()
                                        .icon(crate::connections::connection_type_icon(
                                            database_type,
                                        ))
                                        .label(database_type.as_str())
                                        .map(|button| {
                                            if chosen {
                                                button.primary()
                                            } else {
                                                button.outline()
                                            }
                                        })
                                        .on_click(cx.listener(move |this, _, _window, cx| {
                                            this.toggle_draft_database_type(database_type, cx);
                                        }))
                                },
                            ),
                        ))
                        .when(
                            self.draft_database_types.is_empty(),
                            |this| {
                                this.child(div().text_xs().text_color(muted).child(
                                    SharedString::from(t!("editor.snippet.works_in_none_chosen")),
                                ))
                            },
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .px_2()
                    .py_1()
                    .rounded(px(4.))
                    .bg(preview_background)
                    .child(Icon::new(IconName::Zap).xsmall().text_color(warning))
                    .child(div().font_family(mono).child(preview_word))
                    .child(div().flex_1())
                    .child(div().text_xs().text_color(muted).child(preview_name)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .when(self.trigger.is_some(), |this| {
                        this.child(
                            Button::new("trigger-remove")
                                .small()
                                .ghost()
                                .icon(IconName::Trash)
                                .label(t!("editor.snippet.remove_trigger"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.store_trigger(None, Vec::new(), window, cx);
                                    this.set_trigger_popover_open(false, window, cx);
                                })),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new("trigger-cancel")
                            .small()
                            .outline()
                            .label(t!("shell.common.cancel"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.set_trigger_popover_open(false, window, cx);
                            })),
                    )
                    .child(
                        Button::new("trigger-set")
                            .small()
                            .primary()
                            .disabled(!valid)
                            .label(t!("editor.snippet.set_trigger"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.apply_trigger(window, cx);
                            })),
                    ),
            )
    }

    /// SQL/Script switch in the footer. Which one a snippet is decides its
    /// highlighting and completions, and where it makes sense to insert it.
    fn render_kind_toggle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex().gap_1().children(
            [EditorKind::Query, EditorKind::Script]
                .into_iter()
                .map(|kind| {
                    Button::new(("snippet-kind", kind as usize))
                        .small()
                        .outline()
                        .label(match kind {
                            EditorKind::Query => t!("editor.snippet.kind_query"),
                            EditorKind::Script => t!("editor.snippet.kind_script"),
                        })
                        .when(self.kind == kind, |button| button.primary())
                        .on_click(cx.listener(move |this, _event, window, cx| {
                            this.set_kind(kind, window, cx);
                        }))
                }),
        )
    }

    pub fn get_title(&self) -> String {
        if self.name.is_empty() {
            match self.kind {
                EditorKind::Query => t!("editor.snippet.new_snippet").into_owned(),
                EditorKind::Script => t!("editor.snippet.new_script_snippet").into_owned(),
            }
        } else {
            self.name.clone()
        }
    }
}

impl Focusable for SnippetEditor {
    fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Render for SnippetEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .flex_1()
            .size_full()
            .child(
                // Main code editor area
                Editor::new(&self.editor)
                    .bordered(false)
                    .rounded_none()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_size(px(AppSettings::global(cx).settings.editor.font_size))
                    .size_full(),
            )
            .child(
                // Footer with name input and save button
                h_flex()
                    .gap_2()
                    .p_2()
                    .border_t_1()
                    .bg(cx.theme().title_bar)
                    .border_color(cx.theme().border)
                    // Flush against the bottom of the editor card; the content
                    // mask is rectangular, so round the corners here too.
                    .rounded_b(crate::app::PANEL_RADIUS)
                    .items_center()
                    .child(self.render_kind_toggle(cx))
                    .child(div().flex_1())
                    .child(self.render_trigger_control(cx))
                    .child(
                        Button::new("save-snippet")
                            .small()
                            .outline()
                            .icon(IconName::Save)
                            .label(t!("editor.snippet.save"))
                            .on_click(cx.listener(move |this, _event, window, cx| {
                                this.save(window, cx);
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    #[test]
    fn a_trigger_is_one_identifier() {
        assert_eq!(trigger_problem(""), None);
        assert_eq!(trigger_problem("sel"), None);
        assert_eq!(trigger_problem("_tmp2"), None);
        assert_eq!(trigger_problem("välj"), None);
        assert_eq!(trigger_problem("two words"), Some(TriggerProblem::Spaces));
        assert_eq!(trigger_problem("ten-ago"), None);
        assert_eq!(trigger_problem("-ago"), Some(TriggerProblem::Characters));
        assert_eq!(trigger_problem("2fa"), Some(TriggerProblem::Characters));
        assert_eq!(trigger_problem("sel*"), Some(TriggerProblem::Characters));
    }

    #[test]
    fn query_triggers_are_limited_to_sql_backends() {
        assert!(!trigger_database_type_choices(EditorKind::Query).contains(&DatabaseType::Redis));
        assert!(trigger_database_type_choices(EditorKind::Script).contains(&DatabaseType::Redis));
    }

    /// Set trigger stores the word and the chosen database types on a
    /// snippet that exists at once, without a Save, and removing it clears
    /// both.
    #[gpui::test]
    async fn setting_a_trigger_stores_it_with_its_database_types(cx: &mut TestAppContext) {
        let harness = crate::test_harness::TestHarness::new(cx);
        let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
        let app_database = cx.update(|_, cx| AppDatabase::global(cx).clone());
        let runtime = cx.update(|_, cx| gpui_tokio::Tokio::handle(cx));
        let snippet_id = runtime
            .block_on({
                let app_database = app_database.clone();
                async move {
                    app_database
                        .save_snippet(&SnippetData {
                            id: None,
                            name: "Bloat check".into(),
                            content: "SELECT 1".into(),
                            kind: EditorKind::Query,
                            parent_id: None,
                            is_group: false,
                            position: 0,
                            trigger: None,
                            trigger_database_types: Vec::new(),
                        })
                        .await
                }
            })
            .expect("save the snippet");
        let stored = runtime
            .block_on({
                let app_database = app_database.clone();
                async move { app_database.get_snippet_by_id(snippet_id).await }
            })
            .expect("load")
            .expect("the snippet");

        let editor = cx.update(|window, cx| {
            cx.new(|cx| {
                let mut editor = SnippetEditor::new(EditorKind::Query, window, cx);
                editor.load_snippet(stored, window, cx);
                editor
            })
        });
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_trigger_popover_open(true, window, cx);
            editor.trigger_input.update(cx, |input, cx| {
                input.set_value("bloat", window, cx);
            });
            editor.draft_limited = true;
            editor.toggle_draft_database_type(DatabaseType::CockroachDb, cx);
            editor.toggle_draft_database_type(DatabaseType::PostgreSQL, cx);
            editor.apply_trigger(window, cx);
        });
        let load = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            let app_database = app_database.clone();
            runtime
                .block_on(async move { app_database.get_snippet_by_id(snippet_id).await })
                .expect("load")
                .expect("the snippet")
        };
        // The store runs on tokio, so wait until it has landed.
        let mut stored = load(&mut cx);
        for _ in 0..100 {
            if stored.trigger.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            stored = load(&mut cx);
        }
        assert_eq!(stored.trigger.as_deref(), Some("bloat"));
        assert_eq!(
            stored.trigger_database_types,
            vec![DatabaseType::PostgreSQL, DatabaseType::CockroachDb],
            "stored in the order the choices are shown"
        );
        assert!(editor.read_with(&cx, |editor, _| !editor.trigger_popover_open));

        editor.update_in(&mut cx, |editor, window, cx| {
            editor.store_trigger(None, Vec::new(), window, cx);
        });
        let mut stored = load(&mut cx);
        for _ in 0..100 {
            if stored.trigger.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            stored = load(&mut cx);
        }
        assert_eq!(stored.trigger, None);
        assert!(stored.trigger_database_types.is_empty());
    }

    /// A word that is not one identifier, or a limit with no type chosen,
    /// cannot be set.
    #[gpui::test]
    async fn an_invalid_trigger_is_not_set(cx: &mut TestAppContext) {
        let harness = crate::test_harness::TestHarness::new(cx);
        let mut cx = VisualTestContext::from_window(harness.window_handle.into(), cx);
        let editor =
            cx.update(|window, cx| cx.new(|cx| SnippetEditor::new(EditorKind::Query, window, cx)));
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_trigger_popover_open(true, window, cx);
            editor.trigger_input.update(cx, |input, cx| {
                input.set_value("two words", window, cx);
            });
            editor.apply_trigger(window, cx);
            assert_eq!(editor.trigger, None);

            editor.trigger_input.update(cx, |input, cx| {
                input.set_value("sel", window, cx);
            });
            editor.draft_limited = true;
            editor.apply_trigger(window, cx);
            assert_eq!(editor.trigger, None, "limited to no database type");

            editor.draft_limited = false;
            editor.apply_trigger(window, cx);
            assert_eq!(editor.trigger.as_deref(), Some("sel"));
            assert!(editor.trigger_database_types.is_empty());
        });
    }
}
