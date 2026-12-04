//! Blanco's settings for the `app-update` crate, which does the checking,
//! the dialog and the installing.

use crate::app_settings::AppSettings;
use app_update::{PortableAsset, UpdateConfig, UpdateStrings, Updater};
use gpui::{App, SharedString};
use std::time::Duration;

/// The minisign public key releases are signed with. The secret half is the
/// `MINISIGN_SECRET_KEY` repository secret, which the release workflow signs
/// `SHA256SUMS` with (see `scripts/generate-update-key.sh`). The workflow reads
/// this line, so keep its form.
const UPDATE_PUBLIC_KEY: Option<&str> =
    Some("RWTw5QZHMdaXJeK+RkjKnGxEpQKHVWXqsA3o3Poy75et7vFbMJhMtAW9");

/// The release asset built for this platform and the path of the executable
/// inside it, as produced by `.github/workflows/build-and-package.yml`.
fn portable_asset() -> Option<PortableAsset> {
    let (name, executable) = if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        ("blanco-linux-x86_64", "blanco")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        ("blanco-windows-x86_64.exe", "blanco.exe")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        (
            "blanco-macos-arm64.tar.gz",
            "Blanco.app/Contents/MacOS/Blanco",
        )
    } else {
        return None;
    };
    Some(PortableAsset { name, executable })
}

/// The updater's texts in the current language. The catalog writes
/// placeholders as `%{name}`, the updater as `{name}`, so each is passed
/// through as its own name in braces.
fn strings() -> UpdateStrings {
    let text = |text: std::borrow::Cow<'_, str>| SharedString::from(text.into_owned());
    UpdateStrings {
        dialog_title: text(t!("shell.update.dialog_title")),
        dialog_message: text(t!(
            "shell.update.dialog_message",
            app = "{app}",
            version = "{version}",
            current = "{current}"
        )),
        system_package_hint: text(t!("shell.update.system_package_hint", app = "{app}")),
        manual_hint: text(t!(
            "shell.update.manual_hint",
            app = "{app}",
            version = "{version}"
        )),
        release_notes: text(t!("shell.update.release_notes")),
        no_release_notes: text(t!("shell.update.no_release_notes")),
        update_and_restart: text(t!("shell.update.update_and_restart")),
        open_release_page: text(t!("shell.update.open_release_page")),
        later: text(t!("shell.update.later")),
        skip_version: text(t!("shell.update.skip_version")),
        close: text(t!("shell.update.close")),
        whats_new_title: text(t!(
            "shell.update.whats_new_title",
            app = "{app}",
            version = "{version}"
        )),
        button_update: text(t!("shell.update.update")),
        button_update_tooltip: text(t!(
            "shell.update.update_tooltip",
            app = "{app}",
            version = "{version}"
        )),
        button_updating: text(t!("shell.update.updating")),
        updated_notification: text(t!("shell.update.updated", version = "{version}")),
        up_to_date: text(t!(
            "shell.update.up_to_date",
            app = "{app}",
            current = "{current}"
        )),
        managed: text(t!("shell.update.managed", app = "{app}")),
        check_failed: text(t!("shell.update.check_failed", error = "{error}")),
        update_failed: text(t!("shell.update.update_failed", error = "{error}")),
    }
}

/// Call after the language is set, before the first window opens.
pub fn init(cx: &mut App) {
    app_update::init(
        UpdateConfig {
            app_name: "Blanco".into(),
            data_dir_name: "blanco",
            executable_name: "blanco",
            github_owner: "zanmato",
            github_repo: "blanco",
            current_version: env!("CARGO_PKG_VERSION"),
            public_key: UPDATE_PUBLIC_KEY,
            portable_asset: portable_asset(),
            // scripts/package-deb builds blanco_{version}_amd64.deb.
            deb_package: Some("blanco"),
            force_env: "BLANCO_FORCE_UPDATE",
            check_interval: Duration::from_secs(60 * 60),
            enabled: |cx| AppSettings::global(cx).settings.general.check_for_updates,
            strings: strings(),
        },
        cx,
    );
    cx.observe_global::<crate::i18n::Locale>(|cx| {
        if let Some(updater) = Updater::global(cx) {
            updater.update(cx, |updater, cx| updater.set_strings(strings(), cx));
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    #[test]
    fn embedded_public_key_parses() {
        if let Some(public_key) = super::UPDATE_PUBLIC_KEY {
            minisign_verify::PublicKey::from_base64(public_key)
                .expect("UPDATE_PUBLIC_KEY should be a minisign public key");
        }
    }
}
