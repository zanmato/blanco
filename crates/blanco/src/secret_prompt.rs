//! The dialog `DatabaseService` asks through for a secret that is not stored:
//! a connection set to ask on connect, or a server that wants a password the
//! connection does not have.
//!
//! The service runs on the tokio runtime, so like `KeyringSecretStore` this
//! bridges to one foreground task, which shows one dialog at a time in the
//! active window and replies once it is answered or dismissed.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use gpui::{
    App, AppContext as _, Entity, Focusable as _, ParentElement as _, SharedString, Styled as _,
    Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::{DialogAction, DialogClose, DialogFooter},
    input::{Input, InputEvent, InputState},
    v_flex,
};

use database::{SecretKind, SecretPrompt, SecretPromptRequest, SshChallengeRequest};

/// What one dialog shows.
#[derive(Clone)]
struct PromptContent {
    title: String,
    description: String,
    /// Text from the SSH host, shown as the host wrote it.
    host_text: Option<String>,
    placeholder: SharedString,
    masked: bool,
    retry_reason: Option<String>,
    /// Whether the answer is a secret kept for the session.
    kept_in_memory: bool,
}

impl PromptContent {
    fn secret(request: &SecretPromptRequest) -> Self {
        let (title, description) = prompt_text(request);
        Self {
            title,
            description,
            host_text: None,
            placeholder: placeholder(request.kind),
            masked: true,
            retry_reason: request.retry_reason.clone(),
            kept_in_memory: true,
        }
    }

    fn challenge(challenge: &SshChallengeRequest) -> Self {
        let host_text = [
            challenge.name.trim(),
            challenge.instructions.trim(),
            challenge.prompt.trim(),
        ]
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
        Self {
            title: t!(
                "shell.secret_prompt.challenge_title",
                name = challenge.connection_name
            )
            .into_owned(),
            description: t!(
                "shell.secret_prompt.challenge_description",
                account = challenge.account
            )
            .into_owned(),
            host_text: Some(host_text).filter(|text| !text.is_empty()),
            placeholder: t!("shell.secret_prompt.challenge_placeholder").into(),
            masked: !challenge.echo,
            retry_reason: None,
            kept_in_memory: false,
        }
    }
}

struct PendingPrompt {
    content: PromptContent,
    reply: smol::channel::Sender<Option<String>>,
}

/// The dialog-backed [`SecretPrompt`]. Cheap to clone and `Send`; the dialog
/// itself is opened by the foreground task [`DialogSecretPrompt::install`]
/// spawns.
#[derive(Clone)]
pub struct DialogSecretPrompt {
    sender: smol::channel::Sender<PendingPrompt>,
}

impl DialogSecretPrompt {
    pub fn install(cx: &mut App) -> Arc<Self> {
        let (sender, receiver) = smol::channel::unbounded::<PendingPrompt>();
        cx.spawn(async move |cx| {
            while let Ok(pending) = receiver.recv().await {
                let (answer_sender, answer) = smol::channel::bounded(1);
                let window = cx.update(|cx| {
                    cx.active_window()
                        .or_else(|| cx.windows().into_iter().next())
                });
                let shown = window.is_some_and(|window| {
                    window
                        .update(cx, |_, window, cx| {
                            open_prompt(pending.content.clone(), answer_sender.clone(), window, cx)
                        })
                        .is_ok()
                });
                // Wait for this dialog before showing the next, so prompts
                // never stack.
                let value = if shown {
                    answer.recv().await.ok().flatten()
                } else {
                    None
                };
                pending.reply.try_send(value).ok();
            }
        })
        .detach();
        Arc::new(Self { sender })
    }
}

#[async_trait]
impl SecretPrompt for DialogSecretPrompt {
    async fn ask(&self, request: SecretPromptRequest) -> Result<Option<String>> {
        self.show(PromptContent::secret(&request)).await
    }

    async fn answer_ssh_challenge(&self, challenge: SshChallengeRequest) -> Result<Option<String>> {
        self.show(PromptContent::challenge(&challenge)).await
    }
}

impl DialogSecretPrompt {
    async fn show(&self, content: PromptContent) -> Result<Option<String>> {
        let (reply, receiver) = smol::channel::bounded(1);
        self.sender
            .send(PendingPrompt { content, reply })
            .await
            .map_err(|_| anyhow::anyhow!("Blanco's window is not running"))?;
        Ok(receiver.recv().await.ok().flatten())
    }
}

/// The dialog's title and the sentence under it.
pub(crate) fn prompt_text(request: &SecretPromptRequest) -> (String, String) {
    let name = &request.connection_name;
    let account = &request.account;
    match request.kind {
        SecretKind::Password => (
            t!("shell.secret_prompt.password_title", name = name).into_owned(),
            t!(
                "shell.secret_prompt.password_description",
                account = account
            )
            .into_owned(),
        ),
        SecretKind::SshPassword => (
            t!("shell.secret_prompt.ssh_password_title", name = name).into_owned(),
            t!(
                "shell.secret_prompt.ssh_password_description",
                account = account
            )
            .into_owned(),
        ),
        SecretKind::SshPrivateKeyPassword => (
            t!("shell.secret_prompt.passphrase_title", name = name).into_owned(),
            t!(
                "shell.secret_prompt.passphrase_description",
                account = account
            )
            .into_owned(),
        ),
    }
}

fn open_prompt(
    content: PromptContent,
    answer: smol::channel::Sender<Option<String>>,
    window: &mut Window,
    cx: &mut App,
) {
    let input: Entity<InputState> = cx.new(|cx| {
        InputState::new(window, cx)
            .masked(content.masked)
            .placeholder(content.placeholder.clone())
    });
    let PromptContent {
        title,
        description,
        host_text,
        masked,
        retry_reason,
        kept_in_memory,
        ..
    } = content;
    let submitted = Rc::new(Cell::new(false));

    // Enter in the field confirms, as the Connect button does.
    let enter_subscription = Rc::new(window.subscribe(&input, cx, {
        let answer = answer.clone();
        let submitted = submitted.clone();
        move |input, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                submitted.set(true);
                answer
                    .try_send(Some(input.read(cx).value().to_string()))
                    .ok();
                window.close_dialog(cx);
            }
        }
    }));

    window.open_dialog(cx, {
        let input = input.clone();
        move |dialog, _, cx| {
            let _keep_subscribed = &enter_subscription;
            let answer_ok = answer.clone();
            let answer_close = answer.clone();
            let submitted_ok = submitted.clone();
            let submitted_close = submitted.clone();
            let input_ok = input.clone();
            dialog
                .title(title.clone())
                .w(px(420.))
                .child(
                    v_flex()
                        .gap_3()
                        .child(div().text_sm().child(description.clone()))
                        .when_some(host_text.clone(), |this, host_text| {
                            this.child(
                                div()
                                    .text_sm()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .child(host_text),
                            )
                        })
                        .when_some(retry_reason.clone(), |this, reason| {
                            this.child(div().text_xs().text_color(cx.theme().danger).child(
                                SharedString::from(t!(
                                    "shell.secret_prompt.not_accepted",
                                    reason = reason
                                )),
                            ))
                        })
                        .child(Input::new(&input).when(masked, |input| input.mask_toggle()))
                        .when(kept_in_memory, |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(SharedString::from(t!(
                                        "shell.secret_prompt.kept_in_memory"
                                    ))),
                            )
                        }),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            DialogClose::new().child(
                                Button::new("secret-prompt-cancel")
                                    .label(t!("shell.common.cancel"))
                                    .outline(),
                            ),
                        )
                        .child(
                            DialogAction::new().child(
                                Button::new("secret-prompt-connect")
                                    .primary()
                                    .label(t!("shell.secret_prompt.connect")),
                            ),
                        ),
                )
                .on_ok(move |_, _, cx| {
                    submitted_ok.set(true);
                    answer_ok
                        .try_send(Some(input_ok.read(cx).value().to_string()))
                        .ok();
                    true
                })
                .on_close(move |_, _, _| {
                    if !submitted_close.get() {
                        answer_close.try_send(None).ok();
                    }
                })
        }
    });
    input.focus_handle(cx).focus(window, cx);
}

fn placeholder(kind: SecretKind) -> SharedString {
    match kind {
        SecretKind::Password => t!("shell.secret_prompt.password_placeholder"),
        SecretKind::SshPassword => t!("shell.secret_prompt.ssh_password_placeholder"),
        SecretKind::SshPrivateKeyPassword => t!("shell.secret_prompt.passphrase_placeholder"),
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_names_the_connection_and_account() {
        let request = SecretPromptRequest {
            connection_id: 1,
            connection_name: "Billing (prod)".to_string(),
            kind: SecretKind::Password,
            account: "alice@db.example.com".to_string(),
            retry_reason: None,
        };
        assert_eq!(
            prompt_text(&request),
            (
                "Password for Billing (prod)".to_string(),
                "Enter the password for alice@db.example.com.".to_string()
            )
        );
        assert_eq!(
            placeholder(SecretKind::SshPrivateKeyPassword),
            "SSH key passphrase"
        );
    }

    #[test]
    fn ssh_challenge_shows_the_host_question_and_masks_unless_it_echoes() {
        let challenge = SshChallengeRequest {
            connection_id: 1,
            connection_name: "Billing (prod)".to_string(),
            account: "alice@bastion:22".to_string(),
            name: String::new(),
            instructions: "Open your authenticator app.".to_string(),
            prompt: "Verification code: ".to_string(),
            echo: false,
        };
        let content = PromptContent::challenge(&challenge);
        assert_eq!(content.title, "SSH Sign-in for Billing (prod)");
        assert_eq!(
            content.host_text.as_deref(),
            Some("Open your authenticator app.\nVerification code:")
        );
        assert!(content.masked);
        assert!(!content.kept_in_memory, "a one-time code is not kept");

        let echoed = PromptContent::challenge(&SshChallengeRequest {
            echo: true,
            ..challenge
        });
        assert!(!echoed.masked);
    }
}
