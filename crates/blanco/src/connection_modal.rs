mod file_form;
mod mssql;
mod redis;
mod server_form;
mod shared;
mod types;

use file_form::FileForm;
use mssql::MssqlForm;
use server_form::{CLICKHOUSE_SPEC, COCKROACHDB_SPEC, MYSQL_SPEC, POSTGRES_SPEC, ServerForm};
use types::ConnectorType;

use gpui::{
    App, AppContext, Context, Entity, FocusHandle, Focusable, InteractiveElement, IntoElement,
    ParentElement, Render, Styled, Window, div, prelude::FluentBuilder,
};
use gpui_component::{
    ActiveTheme, Icon, IconName, IndexPath, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputState},
    select::{Select, SelectState},
    switch::Switch,
    v_flex,
};

use app_database::{ConnectionData, EnvironmentType};
use database::SecretKind;

pub struct NewConnectionModal {
    focus_handle: FocusHandle,
    name_input: Entity<InputState>,
    db_type_select: Entity<SelectState<Vec<String>>>,
    environment_type_select: Entity<SelectState<Vec<String>>>,
    read_only: bool,
    only_configured_database: bool,
    open_default_schema: bool,
    advanced_expanded: bool,
    /// Minutes of inactivity before the connection is closed. Empty follows
    /// the global setting.
    idle_timeout_input: Entity<InputState>,
    /// Secrets asked for when the connection opens instead of stored. One
    /// list for the dialog, since every backend's form edits the same
    /// connection.
    ask_secrets: Vec<SecretKind>,
    sqlite_form: FileForm,
    duckdb_form: FileForm,
    postgres_form: ServerForm,
    cockroach_form: ServerForm,
    mysql_form: ServerForm,
    clickhouse_form: ServerForm,
    mssql_form: MssqlForm,
    redis_form: redis::RedisForm,
    is_testing: bool,
    test_feedback: Option<Result<(), String>>,
    editing_connection_id: Option<i64>,
    db_type_locked: bool,
    #[cfg(test)]
    last_test_result: Option<Result<(), String>>,
}

impl NewConnectionModal {
    pub fn with_connection_data(
        window: &mut Window,
        cx: &mut Context<Self>,
        connection_data: Option<ConnectionData>,
    ) -> Self {
        // In `DatabaseType::ALL` order, which `index()` selects from.
        let db_types: Vec<String> = blanco_core::DatabaseType::ALL
            .iter()
            .map(|db_type| db_type.as_str().to_string())
            .collect();

        let (initial_name, initial_db_type, editing_connection_id, db_type_locked) =
            if let Some(conn) = &connection_data {
                let conn_id = conn.id;
                let db_type_index = conn.db_type.index();
                // An unsaved connection is a duplicate being filled in: its
                // type is still free to change.
                (
                    conn.name.clone(),
                    Some(db_type_index),
                    conn_id,
                    conn_id.is_some(),
                )
            } else {
                (String::new(), Some(0), None, false)
            };

        let name_input = cx.new(|cx| {
            let mut input =
                InputState::new(window, cx).placeholder(t!("connection_dialog.connection_name"));
            if !initial_name.is_empty() {
                input.set_value(initial_name, window, cx);
            }
            input
        });

        let db_type_select = cx
            .new(|cx| SelectState::new(db_types, initial_db_type.map(IndexPath::new), window, cx));

        let tags = blanco_core::environment_tags();
        let environment_types: Vec<String> = tags.iter().map(|tag| tag.name.clone()).collect();
        let current_environment = connection_data
            .as_ref()
            .map_or(EnvironmentType::DEV, |connection| {
                connection.environment_type
            });
        let initial_env_index = tags
            .iter()
            .position(|tag| tag.id == current_environment)
            .or_else(|| tags.iter().position(|tag| tag.id == EnvironmentType::DEV));
        let environment_type_select = cx.new(|cx| {
            SelectState::new(
                environment_types,
                initial_env_index.map(IndexPath::new),
                window,
                cx,
            )
        });

        let conn_ref = connection_data.as_ref();
        let read_only = conn_ref.is_some_and(|connection| connection.read_only);
        let only_configured_database =
            conn_ref.is_some_and(|connection| connection.only_configured_database);
        let open_default_schema = conn_ref.is_none_or(|connection| connection.open_default_schema);
        let idle_timeout_minutes = conn_ref.and_then(|connection| connection.idle_timeout_minutes);
        let global_idle_minutes = crate::app_settings::AppSettings::global(cx)
            .settings
            .database
            .idle_disconnect_minutes;
        let idle_placeholder = if global_idle_minutes == 0 {
            t!("connection_dialog.idle_default_never").into_owned()
        } else {
            t!(
                "connection_dialog.idle_default_minutes",
                minutes = global_idle_minutes
            )
            .into_owned()
        };
        let idle_timeout_input = shared::make_input(
            window,
            cx,
            &idle_placeholder,
            false,
            idle_timeout_minutes
                .map(|minutes| minutes.to_string())
                .as_deref(),
        );
        let ask_secrets = conn_ref
            .map(|connection| connection.ask_secrets.clone())
            .unwrap_or_default();
        let sqlite_form = FileForm::new(blanco_core::DatabaseType::SQLite, window, cx, conn_ref);
        let duckdb_form = FileForm::new(blanco_core::DatabaseType::DuckDb, window, cx, conn_ref);
        let postgres_form = ServerForm::new(&POSTGRES_SPEC, window, cx, conn_ref);
        let cockroach_form = ServerForm::new(&COCKROACHDB_SPEC, window, cx, conn_ref);
        let mysql_form = ServerForm::new(&MYSQL_SPEC, window, cx, conn_ref);
        let clickhouse_form = ServerForm::new(&CLICKHOUSE_SPEC, window, cx, conn_ref);
        let mssql_form = MssqlForm::new(window, cx, conn_ref);
        let redis_form = redis::RedisForm::new(window, cx, conn_ref);

        Self {
            focus_handle: cx.focus_handle(),
            name_input,
            db_type_select,
            environment_type_select,
            read_only,
            only_configured_database,
            open_default_schema,
            // Open on a connection that already overrides a default.
            advanced_expanded: idle_timeout_minutes.is_some(),
            idle_timeout_input,
            ask_secrets,
            sqlite_form,
            duckdb_form,
            postgres_form,
            cockroach_form,
            mysql_form,
            clickhouse_form,
            mssql_form,
            redis_form,
            is_testing: false,
            test_feedback: None,
            editing_connection_id,
            db_type_locked,
            #[cfg(test)]
            last_test_result: None,
        }
    }

    fn get_selected_connector_type(&self, cx: &App) -> ConnectorType {
        let selected = self
            .db_type_select
            .read(cx)
            .selected_value()
            .unwrap_or(&"SQLite".to_string())
            .clone();
        ConnectorType::from_str(&selected)
    }

    fn get_selected_environment_type(&self, cx: &App) -> EnvironmentType {
        let selected = self.environment_type_select.read(cx).selected_value();
        blanco_core::environment_tags()
            .into_iter()
            .find(|tag| Some(&tag.name) == selected)
            .map_or(EnvironmentType::DEV, |tag| tag.id)
    }

    fn validate(&self, connector_type: &ConnectorType, cx: &App) -> Option<String> {
        if self.idle_timeout_minutes(cx).is_err() {
            return Some(t!("connection_dialog.errors.idle_timeout_not_number").into_owned());
        }
        match connector_type {
            ConnectorType::SQLite => self.sqlite_form.validate(cx),
            ConnectorType::DuckDb => self.duckdb_form.validate(cx),
            ConnectorType::PostgreSQL => self.postgres_form.validate(cx),
            ConnectorType::CockroachDb => self.cockroach_form.validate(cx),
            ConnectorType::MySQL => self.mysql_form.validate(cx),
            ConnectorType::ClickHouse => self.clickhouse_form.validate(cx),
            ConnectorType::MsSql => self.mssql_form.validate(cx),
            ConnectorType::Redis => self.redis_form.validate(cx),
        }
    }

    fn build_connection_data(
        &self,
        connector_type: &ConnectorType,
        name: String,
        environment_type: EnvironmentType,
        cx: &App,
    ) -> Option<ConnectionData> {
        let mut connection = match connector_type {
            ConnectorType::SQLite => {
                self.sqlite_form
                    .get_connection_data(name, environment_type, cx)
            }
            ConnectorType::DuckDb => {
                self.duckdb_form
                    .get_connection_data(name, environment_type, cx)
            }
            ConnectorType::PostgreSQL => {
                self.postgres_form
                    .get_connection_data(name, environment_type, cx)
            }
            ConnectorType::CockroachDb => {
                self.cockroach_form
                    .get_connection_data(name, environment_type, cx)
            }
            ConnectorType::MySQL => self
                .mysql_form
                .get_connection_data(name, environment_type, cx),
            ConnectorType::ClickHouse => {
                self.clickhouse_form
                    .get_connection_data(name, environment_type, cx)
            }
            ConnectorType::MsSql => self
                .mssql_form
                .get_connection_data(name, environment_type, cx),
            ConnectorType::Redis => self
                .redis_form
                .get_connection_data(name, environment_type, cx),
        }?;
        connection.read_only = self.read_only;
        connection.idle_timeout_minutes = self.idle_timeout_minutes(cx).ok().flatten();
        connection.only_configured_database =
            self.only_configured_database && connection.db_type.dialect().lists_server_databases();
        connection.open_default_schema = self.open_default_schema;
        Some(connection)
    }

    /// The idle timeout override, `None` when the field is empty.
    fn idle_timeout_minutes(&self, cx: &App) -> Result<Option<u32>, std::num::ParseIntError> {
        let value = self.idle_timeout_input.read(cx).value();
        let value = value.trim();
        if value.is_empty() {
            return Ok(None);
        }
        value.parse().map(Some)
    }

    pub fn test_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_testing {
            return;
        }

        self.test_feedback = None;
        let connector_type = self.get_selected_connector_type(cx);

        if let Some(error) = self.validate(&connector_type, cx) {
            self.test_feedback = Some(Err(error));
            cx.notify();
            return;
        }

        let name = self.name_input.read(cx).value().to_string();
        let name = if name.is_empty() {
            "test".to_string()
        } else {
            name
        };
        let environment_type = self.get_selected_environment_type(cx);

        let connection_data =
            match self.build_connection_data(&connector_type, name, environment_type, cx) {
                Some(data) => data,
                None => {
                    self.test_feedback = Some(Err(
                        t!("connection_dialog.errors.required_fields").into_owned()
                    ));
                    cx.notify();
                    return;
                }
            };

        let mut data_with_id = connection_data;
        self.apply_ask_secrets(&mut data_with_id);
        data_with_id.id = Some(0);
        let config = match data_with_id.to_connection_config() {
            Some(c) => c,
            None => {
                self.test_feedback = Some(Err(
                    t!("connection_dialog.errors.config_failed").into_owned()
                ));
                cx.notify();
                return;
            }
        };

        self.is_testing = true;
        cx.notify();

        let db_service = database::DatabaseService::global(cx).clone();

        cx.spawn_in(window, async move |this, window| {
            let result = db_service.test_connection(&config).await;

            this.update_in(window, |modal, _window, cx| {
                modal.is_testing = false;
                cx.notify();

                #[cfg(test)]
                {
                    modal.last_test_result = Some(
                        result
                            .as_ref()
                            .map(|_| ())
                            .map_err(|err| format!("{err:#}")),
                    );
                }

                modal.test_feedback = Some(result.map_err(|err| {
                    t!("connection_dialog.test_failed", error = format!("{err:#}")).into_owned()
                }));
            })
            .ok();
        })
        .detach();
    }

    /// Tick or untick Ask on connect for `kind`. Ticking empties that secret
    /// in every form, since an asked secret is never stored.
    pub(crate) fn set_ask_secret(
        &mut self,
        kind: SecretKind,
        ask: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ask_secrets.retain(|asked| *asked != kind);
        if ask {
            self.ask_secrets.push(kind);
            for input in self.secret_inputs(kind) {
                input.update(cx, |input, cx| input.set_value("", window, cx));
            }
        }
        cx.notify();
    }

    /// Mark the ticked secrets as asked on `connection` and drop their values.
    /// A database file has no password, and SSH secrets only matter with a
    /// tunnel.
    fn apply_ask_secrets(&self, connection: &mut ConnectionData) {
        let uses_ssh = connection.uses_ssh_tunnel();
        connection.ask_secrets = self
            .ask_secrets
            .iter()
            .copied()
            .filter(|kind| match kind {
                SecretKind::Password => !connection.db_type.dialect().is_file_based(),
                SecretKind::SshPassword | SecretKind::SshPrivateKeyPassword => uses_ssh,
            })
            .collect();
        for kind in connection.ask_secrets.clone() {
            match kind {
                SecretKind::Password => connection.password = None,
                SecretKind::SshPassword => connection.ssh_password = None,
                SecretKind::SshPrivateKeyPassword => connection.ssh_private_key_password = None,
            }
        }
    }

    fn secret_inputs(&self, kind: SecretKind) -> Vec<Entity<InputState>> {
        let servers = [
            &self.postgres_form,
            &self.cockroach_form,
            &self.mysql_form,
            &self.clickhouse_form,
        ];
        match kind {
            SecretKind::Password => servers
                .iter()
                .map(|form| form.password_input.clone())
                .chain([
                    self.mssql_form.password_input.clone(),
                    self.redis_form.password_input.clone(),
                ])
                .collect(),
            SecretKind::SshPassword => servers
                .iter()
                .map(|form| form.ssh_password_input.clone())
                .chain([
                    self.mssql_form.ssh_password_input.clone(),
                    self.redis_form.ssh_password_input.clone(),
                ])
                .collect(),
            SecretKind::SshPrivateKeyPassword => servers
                .iter()
                .map(|form| form.ssh_private_key_password_input.clone())
                .chain([
                    self.mssql_form.ssh_private_key_password_input.clone(),
                    self.redis_form.ssh_private_key_password_input.clone(),
                ])
                .collect(),
        }
    }

    pub fn get_connection_data(&self, cx: &App) -> Option<ConnectionData> {
        let name = self.name_input.read(cx).value().to_string();
        if name.is_empty() {
            return None;
        }

        let connector_type = self.get_selected_connector_type(cx);
        let environment_type = self.get_selected_environment_type(cx);

        let mut connection =
            self.build_connection_data(&connector_type, name, environment_type, cx)?;

        if let Some(editing_id) = self.editing_connection_id {
            connection.id = Some(editing_id);
        }

        self.apply_ask_secrets(&mut connection);
        Some(connection)
    }
}

#[cfg(test)]
impl NewConnectionModal {
    /// Most recent `test_connection` outcome, consumed so a subsequent attempt
    /// starts from a clean slate. `None` until a test has completed.
    pub fn take_test_result(&mut self) -> Option<Result<(), String>> {
        self.last_test_result.take()
    }

    pub fn is_testing(&self) -> bool {
        self.is_testing
    }

    /// Set the connection name (required by `get_connection_data`).
    pub fn set_name(&self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.name_input
            .update(cx, |state, cx| state.set_value(name, window, cx));
    }

    /// Select the database type by its display label (e.g. "PostgreSQL").
    pub fn select_db_type(&self, label: &str, window: &mut Window, cx: &mut Context<Self>) {
        let index = blanco_core::DatabaseType::from_name(label)
            .unwrap_or_else(|| panic!("no backend named {label}"))
            .index();
        self.db_type_select.update(cx, |state, cx| {
            state.set_selected_index(Some(IndexPath::new(index)), window, cx);
        });
    }

    /// Populate the host/port/database/username/password inputs of the form
    /// matching the currently selected connector type.
    #[allow(clippy::too_many_arguments)]
    pub fn set_network_credentials(
        &self,
        host: &str,
        port: &str,
        database: &str,
        username: &str,
        password: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let inputs = match self.get_selected_connector_type(cx) {
            ConnectorType::PostgreSQL => (
                &self.postgres_form.host_input,
                &self.postgres_form.port_input,
                &self.postgres_form.database_input,
                &self.postgres_form.username_input,
                &self.postgres_form.password_input,
            ),
            ConnectorType::CockroachDb => (
                &self.cockroach_form.host_input,
                &self.cockroach_form.port_input,
                &self.cockroach_form.database_input,
                &self.cockroach_form.username_input,
                &self.cockroach_form.password_input,
            ),
            ConnectorType::MySQL => (
                &self.mysql_form.host_input,
                &self.mysql_form.port_input,
                &self.mysql_form.database_input,
                &self.mysql_form.username_input,
                &self.mysql_form.password_input,
            ),
            ConnectorType::ClickHouse => (
                &self.clickhouse_form.host_input,
                &self.clickhouse_form.port_input,
                &self.clickhouse_form.database_input,
                &self.clickhouse_form.username_input,
                &self.clickhouse_form.password_input,
            ),
            ConnectorType::MsSql => (
                &self.mssql_form.host_input,
                &self.mssql_form.port_input,
                &self.mssql_form.database_input,
                &self.mssql_form.username_input,
                &self.mssql_form.password_input,
            ),
            ConnectorType::Redis => (
                &self.redis_form.host_input,
                &self.redis_form.port_input,
                &self.redis_form.database_input,
                &self.redis_form.username_input,
                &self.redis_form.password_input,
            ),
            ConnectorType::SQLite | ConnectorType::DuckDb => {
                panic!("set_network_credentials called for a database file; use set_file_path")
            }
        };
        let (host_input, port_input, database_input, username_input, password_input) = inputs;
        host_input.update(cx, |state, cx| state.set_value(host, window, cx));
        port_input.update(cx, |state, cx| state.set_value(port, window, cx));
        database_input.update(cx, |state, cx| state.set_value(database, window, cx));
        username_input.update(cx, |state, cx| state.set_value(username, window, cx));
        password_input.update(cx, |state, cx| state.set_value(password, window, cx));
    }

    /// Set the database file path of the selected file-based backend.
    pub fn set_file_path(&self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        let form = match self.get_selected_connector_type(cx) {
            ConnectorType::DuckDb => &self.duckdb_form,
            _ => &self.sqlite_form,
        };
        form.file_path_input
            .update(cx, |state, cx| state.set_value(path, window, cx));
    }

    /// Enable SSH on the active form and populate its tunnel fields.
    pub fn set_ssh_credentials(
        &mut self,
        ssh_host: &str,
        ssh_port: &str,
        ssh_user: &str,
        ssh_password: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let inputs = match self.get_selected_connector_type(cx) {
            ConnectorType::PostgreSQL => {
                self.postgres_form.ssh_enabled = true;
                (
                    &self.postgres_form.ssh_host_input,
                    &self.postgres_form.ssh_port_input,
                    &self.postgres_form.ssh_user_input,
                    &self.postgres_form.ssh_password_input,
                )
            }
            ConnectorType::CockroachDb => {
                self.cockroach_form.ssh_enabled = true;
                (
                    &self.cockroach_form.ssh_host_input,
                    &self.cockroach_form.ssh_port_input,
                    &self.cockroach_form.ssh_user_input,
                    &self.cockroach_form.ssh_password_input,
                )
            }
            ConnectorType::MySQL => {
                self.mysql_form.ssh_enabled = true;
                (
                    &self.mysql_form.ssh_host_input,
                    &self.mysql_form.ssh_port_input,
                    &self.mysql_form.ssh_user_input,
                    &self.mysql_form.ssh_password_input,
                )
            }
            ConnectorType::ClickHouse => {
                self.clickhouse_form.ssh_enabled = true;
                (
                    &self.clickhouse_form.ssh_host_input,
                    &self.clickhouse_form.ssh_port_input,
                    &self.clickhouse_form.ssh_user_input,
                    &self.clickhouse_form.ssh_password_input,
                )
            }
            ConnectorType::MsSql => {
                self.mssql_form.ssh_enabled = true;
                (
                    &self.mssql_form.ssh_host_input,
                    &self.mssql_form.ssh_port_input,
                    &self.mssql_form.ssh_user_input,
                    &self.mssql_form.ssh_password_input,
                )
            }
            ConnectorType::Redis => {
                self.redis_form.ssh_enabled = true;
                (
                    &self.redis_form.ssh_host_input,
                    &self.redis_form.ssh_port_input,
                    &self.redis_form.ssh_user_input,
                    &self.redis_form.ssh_password_input,
                )
            }
            ConnectorType::SQLite | ConnectorType::DuckDb => {
                panic!("set_ssh_credentials called for a database file, which has no SSH support")
            }
        };
        let (host_input, port_input, user_input, password_input) = inputs;
        host_input.update(cx, |state, cx| state.set_value(ssh_host, window, cx));
        port_input.update(cx, |state, cx| state.set_value(ssh_port, window, cx));
        user_input.update(cx, |state, cx| state.set_value(ssh_user, window, cx));
        password_input.update(cx, |state, cx| state.set_value(ssh_password, window, cx));
    }
}

impl Focusable for NewConnectionModal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for NewConnectionModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let connector_type = self.get_selected_connector_type(cx);

        // The dialog focuses this handle when it opens; the close button and
        // Escape dispatch `Cancel` along the focused element's path, so the
        // handle has to be attached here for the dialog host to receive it.
        v_flex().track_focus(&self.focus_handle).gap_4().child(
            v_flex()
                .gap_4()
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .child(t!("connection_dialog.connection_name")),
                        )
                        .child(Input::new(&self.name_input)),
                )
                .child(
                    h_flex()
                        .gap_3()
                        .child(
                            v_flex()
                                .flex_1()
                                .gap_2()
                                .child(div().text_sm().child(t!("connection_dialog.type")))
                                .child(
                                    Select::new(&self.db_type_select).disabled(self.db_type_locked),
                                ),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .gap_2()
                                .child(div().text_sm().child(t!("connection_dialog.environment")))
                                .child(Select::new(&self.environment_type_select)),
                        ),
                )
                .child(
                    Switch::new("connection-read-only-switch")
                        .checked(self.read_only)
                        .label(t!("connection_dialog.read_only").into_owned())
                        .on_click(cx.listener(|modal, checked, _window, cx| {
                            modal.read_only = *checked;
                            cx.notify();
                        })),
                )
                .when(
                    database::DatabaseType::from(connector_type.clone())
                        .dialect()
                        .lists_server_databases(),
                    |this| {
                        this.child(
                            Switch::new("connection-only-configured-database-switch")
                                .checked(self.only_configured_database)
                                .label(
                                    t!("connection_dialog.only_configured_database").into_owned(),
                                )
                                .on_click(cx.listener(|modal, checked, _window, cx| {
                                    modal.only_configured_database = *checked;
                                    cx.notify();
                                })),
                        )
                    },
                )
                .when(
                    database::DatabaseType::from(connector_type.clone())
                        .dialect()
                        .current_namespace_query()
                        .is_some(),
                    |this| {
                        this.child(
                            Switch::new("connection-open-default-schema-switch")
                                .checked(self.open_default_schema)
                                .label(t!("connection_dialog.open_default_schema").into_owned())
                                .on_click(cx.listener(|modal, checked, _window, cx| {
                                    modal.open_default_schema = *checked;
                                    cx.notify();
                                })),
                        )
                    },
                )
                .child(match connector_type {
                    ConnectorType::SQLite => self.sqlite_form.render(cx),
                    ConnectorType::DuckDb => self.duckdb_form.render(cx),
                    ConnectorType::PostgreSQL => server_form::render(
                        |modal| &mut modal.postgres_form,
                        &self.postgres_form,
                        &self.ask_secrets,
                        cx,
                    ),
                    ConnectorType::CockroachDb => server_form::render(
                        |modal| &mut modal.cockroach_form,
                        &self.cockroach_form,
                        &self.ask_secrets,
                        cx,
                    ),
                    ConnectorType::MySQL => server_form::render(
                        |modal| &mut modal.mysql_form,
                        &self.mysql_form,
                        &self.ask_secrets,
                        cx,
                    ),
                    ConnectorType::ClickHouse => server_form::render(
                        |modal| &mut modal.clickhouse_form,
                        &self.clickhouse_form,
                        &self.ask_secrets,
                        cx,
                    ),
                    ConnectorType::MsSql => mssql::render(self, cx),
                    ConnectorType::Redis => redis::render(self, cx),
                })
                .child(
                    Button::new("connection-advanced-toggle")
                        .ghost()
                        .xsmall()
                        .child(if self.advanced_expanded {
                            t!("connection_dialog.hide_advanced")
                        } else {
                            t!("connection_dialog.show_advanced")
                        })
                        .icon(if self.advanced_expanded {
                            IconName::ChevronUp
                        } else {
                            IconName::ChevronDown
                        })
                        .on_click(cx.listener(|modal, _event, _window, cx| {
                            modal.advanced_expanded = !modal.advanced_expanded;
                            cx.notify();
                        })),
                )
                .when(self.advanced_expanded, |this| {
                    this.child(
                        v_flex()
                            .gap_2()
                            .child(div().text_sm().child(t!("connection_dialog.idle_timeout")))
                            .child(Input::new(&self.idle_timeout_input))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(t!("connection_dialog.idle_timeout_help")),
                            ),
                    )
                })
                .when_some(self.test_feedback.as_ref(), |this, result| {
                    let color = if result.is_ok() {
                        cx.theme().green
                    } else {
                        cx.theme().danger
                    };
                    this.child(
                        h_flex()
                            .items_start()
                            .gap_2()
                            .p_3()
                            .rounded(cx.theme().radius)
                            .bg(color.opacity(0.1))
                            .text_color(color)
                            .child(
                                Icon::new(if result.is_ok() {
                                    IconName::Check
                                } else {
                                    IconName::CircleX
                                })
                                .size_4(),
                            )
                            .child(div().flex_1().min_w_0().text_sm().child(match result {
                                Ok(()) => t!("connection_dialog.test_succeeded").into_owned(),
                                Err(error) => error.clone(),
                            })),
                    )
                })
                .when(self.is_testing, |this| {
                    this.child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .p_3()
                            .rounded(cx.theme().radius)
                            .bg(cx.theme().blue.opacity(0.1))
                            .text_color(cx.theme().blue)
                            .child(Icon::new(IconName::LoaderCircle).size_4())
                            .child(div().text_sm().child(t!("connection_dialog.testing"))),
                    )
                }),
        )
    }
}
