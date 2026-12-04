#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[macro_use]
extern crate rust_i18n;

rust_i18n::i18n!("locales", fallback = "en");

#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

mod app;
mod app_settings;
mod assets;
mod backup;
mod command_palette;
mod connection_credentials;
#[cfg(test)]
mod connection_integration_test;
mod connection_modal;
mod connections;
mod copy_handler;
mod custom_themes;
mod dashboards_panel;
mod database_file;
mod editor;
mod export;
mod history_panel;
mod i18n;
mod import;
mod keybindings;
mod logging;
mod mcp;
mod name_filter;
mod object_index;
mod redis_completion;
mod redis_syntax;
mod result_ext;
mod results_panel;
#[cfg(all(feature = "scene-export", not(target_os = "windows")))]
mod scene_export;
#[cfg(feature = "screenshots")]
mod screenshots;
mod script_completion;
mod secret_prompt;
mod settings;
mod snippet_completion;
mod snippets_panel;
mod sql;
mod status_bar;
mod terminal_panel;
#[cfg(test)]
mod test_harness;
mod time_format;
mod update_manager;
mod virtual_keys;
mod windows;

use assets::Assets;
use database::DatabaseService;
use gpui::AssetSource as _;
use gpui_component::ThemeRegistry;
#[cfg(not(all(feature = "scene-export", not(target_os = "windows"))))]
use gpui_platform::application;

use crate::{app_settings::AppSettings, settings::Settings};
use app_database::AppDatabase;

fn main() {
    // Honour `RUST_LOG` when set, otherwise default to a useful baseline so
    // plain runs still surface our own info-level lines without drowning in
    // dependency chatter.
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("blanco=info,warn"));
    let log_file = logging::open_log_file();
    use tracing_subscriber::{Layer, layer::SubscriberExt, util::SubscriberInitExt};
    let subscriber = tracing_subscriber::registry().with(logging::postgres_notices());
    let formatting = tracing_subscriber::fmt::layer();
    match log_file {
        Some(file) => subscriber
            .with(
                formatting
                    .with_writer(logging::StderrAndFile::new(file))
                    .with_ansi(false)
                    .with_filter(env_filter),
            )
            .init(),
        None => subscriber.with(formatting.with_filter(env_filter)).init(),
    }
    logging::install_panic_hook();
    #[cfg(all(feature = "scene-export", not(target_os = "windows")))]
    let app = gpui::Application::with_platform(scene_export::wrap(
        gpui_platform::current_platform(false),
    ));
    #[cfg(not(all(feature = "scene-export", not(target_os = "windows"))))]
    let app = application();
    let app = app
        .with_quit_mode(gpui::QuitMode::LastWindowClosed)
        .with_assets(Assets);

    // Database files to open: those passed on the command line now, and those
    // the platform asks the running app to open later (a double-clicked file
    // on macOS arrives as a `file://` URL rather than an argument).
    let (open_files, open_file_requests) = smol::channel::unbounded();
    let launch_paths = database_file::paths_from_args(std::env::args_os());
    let at_launch = !launch_paths.is_empty();
    if at_launch {
        open_files.try_send(launch_paths).ok();
    }
    app.on_open_urls(move |urls| {
        let paths = database_file::paths_from_urls(&urls);
        if !paths.is_empty() {
            open_files.try_send(paths).ok();
        }
    });

    app.run(move |cx| {
        cx.set_global(database_file::OpenFileRequests {
            receiver: open_file_requests,
            at_launch,
        });
        gpui_component::init(cx);
        blanco_ui::table::init(cx);
        gpui_tokio::init(cx);
        command_palette::CommandPalette::init(cx);
        sql::register_languages();
        redis_syntax::register_language();

        // Get the tokio runtime handle for automatic SSH tunnel establishment
        let runtime_handle = gpui_tokio::Tokio::handle(cx);

        // Initialize app database (for query tabs, history, connections) synchronously.
        // sqlx is built with the `runtime-tokio` feature, so all of its work
        // must be driven on the shared tokio runtime; smol's executor would
        // panic with "this functionality requires a Tokio context".
        let db = runtime_handle.block_on({
            let runtime_handle = runtime_handle.clone();
            async move { AppDatabase::new(runtime_handle).await }
        });

        match db {
            Ok(database) => {
                #[cfg(feature = "screenshots")]
                if screenshots::Scene::from_env().is_some() {
                    screenshots::seed(&database, &runtime_handle);
                }
                cx.set_global(database)
            }
            Err(e) => {
                tracing::error!("Critical: Failed to initialize database: {}", e);
                return;
            }
        }

        // Environment tags are needed to label anything, so load them first.
        let app_database = AppDatabase::global(cx).clone();
        match runtime_handle.block_on(async move { app_database.load_environment_tags().await }) {
            Ok(tags) => blanco_core::set_custom_environment_tags(tags),
            Err(error) => tracing::error!("Failed to load environment tags: {error}"),
        }

        let app_database = AppDatabase::global(cx).clone();
        let legacy_credentials = runtime_handle.block_on({
            let app_database = app_database.clone();
            async move { app_database.load_legacy_connection_credentials().await }
        });
        if let Ok(legacy_credentials) = legacy_credentials {
            match smol::block_on(connection_credentials::migrate_legacy_credentials(
                &legacy_credentials,
                cx,
            )) {
                Ok(()) => {
                    if let Err(error) = runtime_handle.block_on(async move {
                        app_database
                            .drop_legacy_connection_credential_columns()
                            .await
                    }) {
                        tracing::error!(
                            "Failed to remove legacy plaintext credential columns: {error}"
                        );
                    }
                }
                Err(error) => {
                    tracing::error!(
                        "Failed to migrate connection credentials to secure storage: {error}"
                    );
                }
            }
        } else if let Err(error) = legacy_credentials {
            tracing::error!("Failed to read legacy connection credentials: {error}");
        }

        // Initialize database service with tokio runtime handle for automatic SSH tunnel establishment
        let mut db_service = DatabaseService::new(runtime_handle.clone());
        db_service.set_secret_store(connection_credentials::KeyringSecretStore::install(cx));
        db_service.set_secret_prompt(secret_prompt::DialogSecretPrompt::install(cx));
        cx.set_global(db_service);
        mcp::McpService::init(cx);
        object_index::ObjectIndex::init(cx);

        // Load connections from app database and add them to the database service
        let app_database = AppDatabase::global(cx).clone();
        let connections = runtime_handle
            .block_on(async move { app_database.load_connections().await })
            .unwrap_or_default();

        // Secrets are not loaded here; `DatabaseService` fetches them from
        // the keyring when a connection is opened.
        for connection in connections {
            if let Some(config) = connection.to_connection_config() {
                let db_service = DatabaseService::global(cx).clone();
                cx.spawn(async move |_| {
                    db_service.add_connection_config(config).await;
                })
                .detach();
            }
        }

        let app_database = AppDatabase::global(cx).clone();
        let settings = runtime_handle
            .block_on(async move { app_database.load_all_settings().await })
            .unwrap_or_default();

        cx.set_global(results_panel::ColumnLayouts::from_key_values(&settings));
        let app_settings = AppSettings::new(Settings::from_key_values(&settings));
        i18n::init(app_settings.settings.general.language.as_deref(), cx);
        blanco_core::set_connect_timeout_secs(
            app_settings
                .settings
                .database
                .default_connection_timeout_seconds as u64,
        );
        cx.set_global(app_settings);

        settings::keep_fonts_on_theme_reload(cx);

        custom_themes::load_custom_themes(cx);
        load_embedded_themes(cx);
        let theme_name = settings::theme_for_appearance(
            &AppSettings::global(cx).settings.appearance,
            cx.window_appearance(),
        )
        .to_string();
        settings::install_theme(&theme_name, cx);

        settings::apply_font_settings(cx);

        let update_manager = update_manager::UpdateManager::new(cx);
        cx.set_global(update_manager);
        update_manager::UpdateManager::start_polling(cx);

        cx.set_text_rendering_mode(gpui::TextRenderingMode::Subpixel);
        cx.set_app_identity(windows::APP_ID, "Blanco");

        app::init_menus(cx);
        windows::init(cx);
        // A start that fails reports to the status bar, which `windows::init`
        // sets up.
        if AppSettings::global(cx).settings.mcp.enabled {
            mcp::McpService::start(cx);
        }
        cx.spawn(async move |cx| cx.update(windows::restore))
            .detach();

        cx.activate(true);
    });
}

/// Register the themes compiled into the binary, so an installed build has the
/// full set without needing a `themes/` directory next to the working
/// directory.
fn load_embedded_themes(cx: &mut gpui::App) {
    let paths = match Assets.list("themes/") {
        Ok(paths) => paths,
        Err(error) => {
            tracing::error!("Failed to list embedded themes: {error}");
            return;
        }
    };

    for path in paths {
        let content = match Assets.load(&path) {
            Ok(Some(content)) => content,
            Ok(None) => continue,
            Err(error) => {
                tracing::error!("Failed to read embedded theme {path}: {error}");
                continue;
            }
        };
        let content = match std::str::from_utf8(&content) {
            Ok(content) => content,
            Err(error) => {
                tracing::error!("Embedded theme {path} is not valid UTF-8: {error}");
                continue;
            }
        };
        if let Err(error) = ThemeRegistry::global_mut(cx).load_themes_from_str(content) {
            tracing::error!("Failed to load embedded theme {path}: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The themes are only reachable in an installed build if they are embedded
    /// in the binary; before they lived at the repo root and resolved through
    /// the working directory, so a packaged build silently fell back to
    /// gpui-component's built-in theme.
    #[test]
    fn embedded_themes_are_registered_and_parse() {
        let paths = Assets.list("themes/").expect("themes should be embedded");
        assert!(
            paths.iter().any(|p| p.as_ref() == "themes/catppuccin.json"),
            "catppuccin.json missing from the embedded assets, got {paths:?}"
        );

        let mut names = Vec::new();
        for path in &paths {
            let bytes = Assets
                .load(path)
                .unwrap_or_else(|error| panic!("failed to read {path}: {error}"))
                .unwrap_or_else(|| panic!("{path} has no content"));
            let parsed: serde_json::Value = serde_json::from_slice(&bytes)
                .unwrap_or_else(|error| panic!("{path} is not valid JSON: {error}"));
            for theme in parsed["themes"]
                .as_array()
                .unwrap_or_else(|| panic!("{path} has no themes array"))
            {
                names.push(theme["name"].as_str().unwrap_or_default().to_string());
                // Cards are drawn against these, and a misspelled key is
                // silently ignored by the theme loader.
                for key in ["background", "sidebar.background", "border"] {
                    assert!(
                        theme["colors"][key].is_string(),
                        "{path}: {} is missing {key}",
                        theme["name"]
                    );
                }
            }

            // Parsing as JSON only proves the file is well formed. The loader
            // ignores keys it does not recognise, so a token spelled the way
            // Zed spells it (`link.foreground` for `link`) parses cleanly and
            // then silently falls back to gpui-component's default theme.
            // Deserializing into the loader's own type is what catches that.
            let theme_set: gpui_component::ThemeSet = serde_json::from_slice(&bytes)
                .unwrap_or_else(|error| panic!("{path} does not match the theme schema: {error}"));
            let unknown = crate::custom_themes::unknown_keys(
                std::str::from_utf8(&bytes).expect("themes are UTF-8"),
            )
            .unwrap_or_else(|error| panic!("{path}: {error}"));
            assert!(
                unknown.is_empty(),
                "{path} has keys the loader ignores: {unknown:?}"
            );
            for theme in &theme_set.themes {
                let colors = &theme.colors;
                assert!(
                    colors.background.is_some()
                        && colors.title_bar.is_some()
                        && colors.status_bar.is_some()
                        && colors.tab_bar.is_some()
                        && colors.sidebar.is_some()
                        && colors.table.is_some()
                        && colors.table_head.is_some()
                        && colors.link.is_some(),
                    "{path}: {} leaves load-bearing colors unset",
                    theme.name
                );
            }
        }

        for expected in [
            "Catppuccin Latte",
            "Catppuccin Frappe",
            "Catppuccin Macchiato",
            "Catppuccin Mocha",
            "Tokyo Night",
            "Tokyo Night Storm",
            "Tokyo Night Light",
        ] {
            assert!(
                names.iter().any(|n| n == expected),
                "{expected} missing from the embedded themes, got {names:?}"
            );
        }
    }
}
