use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, IntoElement, ParentElement, Styled,
    Subscription, Window, div, prelude::FluentBuilder,
};
use gpui_component::{
    IconName, IndexPath, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputState},
    select::{Select, SelectEvent, SelectState},
    switch::Switch,
    v_flex,
};

use app_database::{ConnectionData, EnvironmentType};

use super::NewConnectionModal;
use super::shared::{
    make_input, optional_value, render_ssh_section, render_ssl_advanced_fields, secret_field,
    validate_ssh_section,
};
use database::{RedisTopology, SecretKind};

/// The topology choices in the order the select lists them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TopologyChoice {
    Standalone,
    Cluster,
    Sentinel,
}

impl TopologyChoice {
    const ALL: [TopologyChoice; 3] = [
        TopologyChoice::Standalone,
        TopologyChoice::Cluster,
        TopologyChoice::Sentinel,
    ];

    fn label(self) -> String {
        match self {
            TopologyChoice::Standalone => t!("connection_dialog.redis_topology_standalone"),
            TopologyChoice::Cluster => t!("connection_dialog.redis_topology_cluster"),
            TopologyChoice::Sentinel => t!("connection_dialog.redis_topology_sentinel"),
        }
        .into_owned()
    }

    fn of(topology: &RedisTopology) -> Self {
        match topology {
            RedisTopology::Standalone => TopologyChoice::Standalone,
            RedisTopology::Cluster { .. } => TopologyChoice::Cluster,
            RedisTopology::Sentinel { .. } => TopologyChoice::Sentinel,
        }
    }
}

/// Seed nodes typed as `host:port` separated by commas or spaces.
fn parse_nodes(text: &str) -> Vec<String> {
    text.split(|c: char| c == ',' || c.is_whitespace())
        .map(str::trim)
        .filter(|node| !node.is_empty())
        .map(str::to_string)
        .collect()
}

fn node_is_valid(node: &str) -> bool {
    node.rsplit_once(':')
        .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok())
}

pub(super) struct RedisForm {
    pub host_input: Entity<InputState>,
    pub port_input: Entity<InputState>,
    pub database_input: Entity<InputState>,
    pub username_input: Entity<InputState>,
    pub password_input: Entity<InputState>,
    pub client_name_input: Entity<InputState>,
    topology_select: Entity<SelectState<Vec<String>>>,
    service_name_input: Entity<InputState>,
    nodes_input: Entity<InputState>,
    tls_enabled: bool,
    verify_certificate: bool,
    tls_advanced_expanded: bool,
    ssl_key_input: Entity<InputState>,
    ssl_cert_input: Entity<InputState>,
    ssl_ca_cert_input: Entity<InputState>,
    pub ssh_enabled: bool,
    pub ssh_host_input: Entity<InputState>,
    pub ssh_port_input: Entity<InputState>,
    pub ssh_user_input: Entity<InputState>,
    pub ssh_password_input: Entity<InputState>,
    pub ssh_private_key_input: Entity<InputState>,
    pub ssh_private_key_password_input: Entity<InputState>,
    pub ssh_jump_hosts_input: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl RedisForm {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<NewConnectionModal>,
        connection_data: Option<&ConnectionData>,
    ) -> Self {
        let is_redis = connection_data
            .map(|c| c.db_type == database::DatabaseType::Redis)
            .unwrap_or(false);
        let conn = if is_redis { connection_data } else { None };

        let port_initial = conn.and_then(|c| c.port).map(|p| p.to_string());
        let ssh_port_initial = conn.and_then(|c| c.ssh_port).map(|p| p.to_string());

        let host_input = make_input(
            window,
            cx,
            "localhost",
            false,
            conn.and_then(|c| c.host.as_deref()),
        );
        let port_input = make_input(window, cx, "6379", false, port_initial.as_deref());
        // Redis "database" is a numeric index (0-15 by default).
        let database_input = make_input(
            window,
            cx,
            "0",
            false,
            conn.and_then(|c| c.database_name.as_deref()),
        );
        let username_input = make_input(
            window,
            cx,
            &t!("connection_dialog.redis_username_placeholder"),
            false,
            conn.and_then(|c| c.username.as_deref()),
        );
        let password_input = make_input(
            window,
            cx,
            &t!("connection_dialog.password_optional"),
            true,
            conn.and_then(|c| c.password.as_deref()),
        );

        let client_name_input = make_input(
            window,
            cx,
            "Blanco",
            false,
            conn.and_then(|c| c.client_name.as_deref()),
        );

        let ssh_host_input = make_input(
            window,
            cx,
            &t!("connection_dialog.ssh_host_placeholder"),
            false,
            conn.and_then(|c| c.ssh_host.as_deref()),
        );
        let ssh_port_input = make_input(window, cx, "22", false, ssh_port_initial.as_deref());
        let ssh_user_input = make_input(
            window,
            cx,
            &t!("connection_dialog.ssh_username_optional"),
            false,
            conn.and_then(|c| c.ssh_user.as_deref()),
        );
        let ssh_password_input = make_input(
            window,
            cx,
            &t!("connection_dialog.ssh_password_optional"),
            true,
            conn.and_then(|c| c.ssh_password.as_deref()),
        );
        let ssh_private_key_input = make_input(
            window,
            cx,
            &t!("connection_dialog.private_key_path_optional"),
            false,
            conn.and_then(|c| c.ssh_private_key_path.as_deref()),
        );
        let ssh_private_key_password_input = make_input(
            window,
            cx,
            &t!("connection_dialog.private_key_password_optional"),
            true,
            conn.and_then(|c| c.ssh_private_key_password.as_deref()),
        );
        let ssh_jump_hosts_input = make_input(
            window,
            cx,
            &t!("connection_dialog.jump_hosts_placeholder"),
            false,
            conn.and_then(|c| c.ssh_jump_hosts.as_deref()),
        );

        let ssh_enabled = conn.map(|c| c.uses_ssh_tunnel()).unwrap_or(false);

        let topology = conn.map(|c| c.redis_topology.clone()).unwrap_or_default();
        let choice = TopologyChoice::of(&topology);
        let topology_select = cx.new(|cx| {
            SelectState::new(
                TopologyChoice::ALL
                    .iter()
                    .map(|choice| choice.label())
                    .collect(),
                TopologyChoice::ALL
                    .iter()
                    .position(|candidate| *candidate == choice)
                    .map(IndexPath::new),
                window,
                cx,
            )
        });
        // The Sentinel and seed node fields come and go with the choice.
        let topology_subscription = cx.subscribe(
            &topology_select,
            |_, _, _: &SelectEvent<Vec<String>>, cx| cx.notify(),
        );
        let (service_name, nodes) = match &topology {
            RedisTopology::Standalone => (None, Vec::new()),
            RedisTopology::Cluster { nodes } => (None, nodes.clone()),
            RedisTopology::Sentinel {
                service_name,
                nodes,
            } => (Some(service_name.as_str()), nodes.clone()),
        };
        let service_name_input = make_input(window, cx, "mymaster", false, service_name);
        let nodes_text = nodes.join(", ");
        let nodes_input = make_input(
            window,
            cx,
            &t!("connection_dialog.redis_nodes_placeholder"),
            false,
            Some(nodes_text.as_str()).filter(|text| !text.is_empty()),
        );

        let tls_enabled = conn
            .and_then(|c| c.ssl_mode.as_deref())
            .is_some_and(|mode| !mode.is_empty() && mode != "disabled");
        let verify_certificate = !conn.is_some_and(|c| c.trust_server_certificate);
        let ssl_key_input = make_input(
            window,
            cx,
            &t!("connection_dialog.ssl_key_path_optional"),
            false,
            conn.and_then(|c| c.ssl_key_path.as_deref()),
        );
        let ssl_cert_input = make_input(
            window,
            cx,
            &t!("connection_dialog.ssl_cert_path_optional"),
            false,
            conn.and_then(|c| c.ssl_cert_path.as_deref()),
        );
        let ssl_ca_cert_input = make_input(
            window,
            cx,
            &t!("connection_dialog.ssl_ca_cert_path_optional"),
            false,
            conn.and_then(|c| c.ssl_ca_cert_path.as_deref()),
        );
        let tls_advanced_expanded = [
            conn.and_then(|c| c.ssl_key_path.as_deref()),
            conn.and_then(|c| c.ssl_cert_path.as_deref()),
            conn.and_then(|c| c.ssl_ca_cert_path.as_deref()),
        ]
        .iter()
        .any(|path| path.is_some_and(|path| !path.is_empty()));

        Self {
            host_input,
            port_input,
            database_input,
            username_input,
            password_input,
            client_name_input,
            topology_select,
            service_name_input,
            nodes_input,
            tls_enabled,
            verify_certificate,
            tls_advanced_expanded,
            ssl_key_input,
            ssl_cert_input,
            ssl_ca_cert_input,
            ssh_enabled,
            ssh_host_input,
            ssh_port_input,
            ssh_user_input,
            ssh_password_input,
            ssh_private_key_input,
            ssh_private_key_password_input,
            ssh_jump_hosts_input,
            _subscriptions: vec![topology_subscription],
        }
    }

    fn topology_choice(&self, cx: &App) -> TopologyChoice {
        self.topology_select
            .read(cx)
            .selected_index(cx)
            .and_then(|index| TopologyChoice::ALL.get(index.row).copied())
            .unwrap_or(TopologyChoice::Standalone)
    }

    fn topology(&self, cx: &App) -> RedisTopology {
        let nodes = parse_nodes(&self.nodes_input.read(cx).value());
        match self.topology_choice(cx) {
            TopologyChoice::Standalone => RedisTopology::Standalone,
            TopologyChoice::Cluster => RedisTopology::Cluster { nodes },
            TopologyChoice::Sentinel => RedisTopology::Sentinel {
                service_name: self.service_name_input.read(cx).value().trim().to_string(),
                nodes,
            },
        }
    }

    pub fn toggle_ssh(&mut self) {
        self.ssh_enabled = !self.ssh_enabled;
    }

    pub fn validate(&self, cx: &App) -> Option<String> {
        if self.ssh_enabled
            && let Some(error) =
                validate_ssh_section(&self.ssh_host_input, &self.ssh_jump_hosts_input, cx)
        {
            return Some(error);
        }
        let host = self.host_input.read(cx).value();
        let port_str = self.port_input.read(cx).value();
        let database = self.database_input.read(cx).value();

        if host.is_empty() {
            return Some(t!("connection_dialog.errors.host_required").into_owned());
        }
        if port_str.is_empty() {
            return Some(t!("connection_dialog.errors.port_required").into_owned());
        }
        if port_str.parse::<u16>().is_err() {
            return Some(t!("connection_dialog.errors.port_invalid").into_owned());
        }
        if !database.is_empty() && database.parse::<u8>().is_err() {
            return Some(t!("connection_dialog.errors.redis_database_index").into_owned());
        }
        let choice = self.topology_choice(cx);
        if choice != TopologyChoice::Standalone {
            // Cluster nodes and the primary a sentinel names are reached at
            // the addresses the servers announce, which a single tunnel
            // cannot cover.
            if self.ssh_enabled {
                return Some(t!("connection_dialog.errors.redis_topology_ssh").into_owned());
            }
            if let Some(node) = parse_nodes(&self.nodes_input.read(cx).value())
                .into_iter()
                .find(|node| !node_is_valid(node))
            {
                return Some(
                    t!("connection_dialog.errors.redis_node_invalid", node = node).into_owned(),
                );
            }
        }
        if choice == TopologyChoice::Cluster && !database.is_empty() && database != "0" {
            return Some(t!("connection_dialog.errors.redis_cluster_database").into_owned());
        }
        if choice == TopologyChoice::Sentinel
            && self.service_name_input.read(cx).value().trim().is_empty()
        {
            return Some(t!("connection_dialog.errors.redis_service_name_required").into_owned());
        }
        None
    }

    pub fn get_connection_data(
        &self,
        name: String,
        environment_type: EnvironmentType,
        cx: &App,
    ) -> Option<ConnectionData> {
        let host = self.host_input.read(cx).value().to_string();
        let port_str = self.port_input.read(cx).value();
        let database = {
            let value = self.database_input.read(cx).value().to_string();
            if value.is_empty() {
                "0".to_string()
            } else {
                value
            }
        };
        let username = self.username_input.read(cx).value().to_string();
        let password = self.password_input.read(cx).value().to_string();

        if host.is_empty() {
            return None;
        }
        let port = port_str.parse::<i32>().ok()?;

        let mut connection = if self.ssh_enabled {
            let ssh_host = self.ssh_host_input.read(cx).value();
            let ssh_port_str = self.ssh_port_input.read(cx).value();
            let ssh_user = self.ssh_user_input.read(cx).value();

            if ssh_host.is_empty() {
                return None;
            }
            let ssh_port = if ssh_port_str.is_empty() {
                22
            } else {
                ssh_port_str.parse::<i32>().ok()?
            };
            let ssh_password = optional_value(&self.ssh_password_input, cx);
            let ssh_private_key_path = optional_value(&self.ssh_private_key_input, cx);
            let ssh_private_key_password = optional_value(&self.ssh_private_key_password_input, cx);

            ConnectionData::new_redis(name, host, port, database, username, password).with_ssh(
                ssh_host.to_string(),
                ssh_port,
                ssh_user.to_string(),
                ssh_password,
                ssh_private_key_path,
                ssh_private_key_password,
            )
        } else {
            ConnectionData::new_redis(name, host, port, database, username, password)
        };
        connection.environment_type = environment_type;
        if self.ssh_enabled {
            connection.ssh_jump_hosts = Some(
                self.ssh_jump_hosts_input
                    .read(cx)
                    .value()
                    .trim()
                    .to_string(),
            )
            .filter(|hosts| !hosts.is_empty());
        }
        connection.client_name = optional_value(&self.client_name_input, cx);
        connection.redis_topology = self.topology(cx);
        connection.ssl_mode = Some(
            if self.tls_enabled {
                "required"
            } else {
                "disabled"
            }
            .to_string(),
        );
        connection.trust_server_certificate = self.tls_enabled && !self.verify_certificate;
        if self.tls_enabled {
            connection.ssl_key_path = optional_value(&self.ssl_key_input, cx);
            connection.ssl_cert_path = optional_value(&self.ssl_cert_input, cx);
            connection.ssl_ca_cert_path = optional_value(&self.ssl_ca_cert_input, cx);
        }
        Some(connection)
    }
}

pub(super) fn render(
    modal: &NewConnectionModal,
    cx: &mut Context<NewConnectionModal>,
) -> AnyElement {
    let form = &modal.redis_form;
    let ssh_enabled = form.ssh_enabled;
    let choice = form.topology_choice(cx);
    let tls_enabled = form.tls_enabled;
    let verify_certificate = form.verify_certificate;
    let tls_advanced_expanded = form.tls_advanced_expanded;
    let host_label = match choice {
        TopologyChoice::Sentinel => t!("connection_dialog.redis_sentinel_host"),
        _ => t!("connection_dialog.host"),
    };
    v_flex()
        .gap_3()
        .child(
            v_flex()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .child(t!("connection_dialog.redis_topology")),
                )
                .child(Select::new(&form.topology_select)),
        )
        .child(
            h_flex()
                .gap_3()
                .child(
                    v_flex()
                        .flex_1()
                        .gap_2()
                        .child(div().text_sm().child(host_label))
                        .child(Input::new(&form.host_input)),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .gap_2()
                        .child(div().text_sm().child(t!("connection_dialog.port")))
                        .child(Input::new(&form.port_input)),
                ),
        )
        .child(
            h_flex()
                .gap_3()
                .child(
                    v_flex()
                        .flex_1()
                        .gap_2()
                        .child(div().text_sm().child(t!("connection_dialog.user")))
                        .child(Input::new(&form.username_input)),
                )
                .child(secret_field(
                    "redis-password-ask",
                    t!("connection_dialog.password"),
                    &form.password_input,
                    SecretKind::Password,
                    &modal.ask_secrets,
                    cx,
                )),
        )
        .child(
            h_flex()
                .gap_3()
                .child(
                    v_flex()
                        .flex_1()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .child(t!("connection_dialog.database_index")),
                        )
                        .child(Input::new(&form.database_input)),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .gap_2()
                        .child(div().text_sm().child(t!("connection_dialog.client_name")))
                        .child(Input::new(&form.client_name_input)),
                ),
        )
        .when(choice == TopologyChoice::Sentinel, |this| {
            this.child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .child(t!("connection_dialog.redis_service_name")),
                    )
                    .child(Input::new(&form.service_name_input)),
            )
        })
        .when(choice != TopologyChoice::Standalone, |this| {
            this.child(
                v_flex()
                    .gap_2()
                    .child(div().text_sm().child(match choice {
                        TopologyChoice::Sentinel => t!("connection_dialog.redis_sentinel_nodes"),
                        _ => t!("connection_dialog.redis_cluster_nodes"),
                    }))
                    .child(Input::new(&form.nodes_input)),
            )
        })
        .child(
            Switch::new("redis-tls-switch")
                .checked(tls_enabled)
                .label("TLS")
                .on_click(cx.listener(|modal, checked, _window, cx| {
                    modal.redis_form.tls_enabled = *checked;
                    cx.notify();
                })),
        )
        .when(tls_enabled, |this| {
            this.child(
                Switch::new("redis-tls-verify-switch")
                    .checked(verify_certificate)
                    .label(t!("connection_dialog.redis_verify_certificate").into_owned())
                    .on_click(cx.listener(|modal, checked, _window, cx| {
                        modal.redis_form.verify_certificate = *checked;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("redis-tls-advanced-toggle")
                    .ghost()
                    .xsmall()
                    .child(if tls_advanced_expanded {
                        t!("connection_dialog.hide_advanced_ssl")
                    } else {
                        t!("connection_dialog.show_advanced_ssl")
                    })
                    .icon(if tls_advanced_expanded {
                        IconName::ChevronUp
                    } else {
                        IconName::ChevronDown
                    })
                    .on_click(cx.listener(|modal, _event, _window, cx| {
                        modal.redis_form.tls_advanced_expanded =
                            !modal.redis_form.tls_advanced_expanded;
                        cx.notify();
                    })),
            )
            .when(tls_advanced_expanded, |this| {
                this.child(render_ssl_advanced_fields(
                    "redis",
                    &form.ssl_key_input,
                    &form.ssl_cert_input,
                    &form.ssl_ca_cert_input,
                    cx,
                ))
            })
        })
        .child(
            div().child(
                h_flex().gap_2().items_center().child(
                    Switch::new("redis-ssh-enabled-switch")
                        .checked(ssh_enabled)
                        .label("SSH")
                        .on_click(cx.listener(|modal, _checked, _window, cx| {
                            modal.redis_form.toggle_ssh();
                            cx.notify();
                        })),
                ),
            ),
        )
        .when(ssh_enabled, |this| {
            this.child(render_ssh_section(
                "redis",
                &form.ssh_host_input,
                &form.ssh_port_input,
                &form.ssh_user_input,
                &form.ssh_password_input,
                &form.ssh_private_key_input,
                &form.ssh_private_key_password_input,
                &modal.ask_secrets,
                &form.ssh_jump_hosts_input,
                cx,
            ))
        })
        .into_any_element()
}
