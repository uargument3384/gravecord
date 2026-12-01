//! Interactive browser CAPTCHA retry flow for authenticated REST requests (e.g. Quest reward claim).

use super::{Root, color, icon};
use crate::net::Request;
use dc_auth::CaptchaChallenge;
use dc_webhost::{BrowserCaptcha, CaptchaEvent};
use gpui::{AnyElement, Context, FontWeight, deferred, div, prelude::*, px, rgba};
use serde_json::Value;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub(super) enum CaptchaContext {
    QuestClaim { quest_id: String },
    QuestBountyClaim { bounty_id: String },
    QuestEnroll { quest_id: String },
}

#[derive(Clone, Debug)]
pub(super) struct PendingRestRequest {
    pub key: String,
    pub method: reqwest::Method,
    pub route: String,
    pub body: Option<Value>,
    pub context: CaptchaContext,
}

pub(super) struct RestCaptchaState {
    pub challenge: CaptchaChallenge,
    pub pending: PendingRestRequest,
    browser: Option<BrowserCaptcha>,
    _poll: Option<gpui::Task<()>>,
    pub retry_note: Option<String>,
}

/// Parses an HTTP 400 CAPTCHA challenge returned inside `Request::Rest`'s envelope.
/// Returns `(challenge, is_invalid_retry)`.
pub(super) fn parse_captcha_response(wrapper: &Value) -> Option<(CaptchaChallenge, bool)> {
    if wrapper["status"].as_u64() != Some(400) {
        return None;
    }
    let body = &wrapper["body"];
    let challenge = CaptchaChallenge::parse(body)?;
    if challenge.sitekey.is_empty() {
        return None;
    }
    let invalid_retry = body["captcha_key"]
        .as_array()
        .is_some_and(|keys| keys.iter().any(|k| k.as_str() == Some("invalid-response")));
    Some((challenge, invalid_retry))
}

fn first_nested_error_message(value: &Value) -> Option<String> {
    if let Some(errs) = value.get("_errors").and_then(Value::as_array) {
        for err in errs {
            if let Some(msg) = err["message"].as_str().filter(|s| !s.is_empty()) {
                return Some(msg.to_owned());
            }
        }
    }
    match value {
        Value::Object(map) => map.values().find_map(first_nested_error_message),
        Value::Array(items) => items.iter().find_map(first_nested_error_message),
        _ => None,
    }
}

/// Extracts a human-readable REST failure message from `Request::Rest`'s wrapper envelope.
pub(super) fn extract_rest_error_message(wrapper: &Value, fallback: &str) -> String {
    let payload = &wrapper["body"];
    if let Some(msg) = payload["message"].as_str().filter(|s| !s.is_empty()) {
        return msg.to_owned();
    }
    if let Some(msg) = first_nested_error_message(&payload["errors"]) {
        return msg;
    }
    let status = wrapper["status"].as_u64().unwrap_or(0);
    let code = payload["code"].as_u64();
    match (status > 0, code) {
        (true, Some(c)) => format!("{fallback} (HTTP {status}, code {c})"),
        (true, None) => format!("{fallback} (HTTP {status})"),
        (false, _) => fallback.to_owned(),
    }
}

impl Root {
    pub(super) fn open_rest_captcha(
        &mut self,
        challenge: CaptchaChallenge,
        pending: PendingRestRequest,
        retry_note: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let mut browser = None;
        let mut note = retry_note;
        if !cfg!(test) && !crate::storage::is_capture_run() {
            match BrowserCaptcha::serve(
                &challenge.sitekey,
                challenge.rqdata.as_deref(),
                challenge.serve_invisible,
            ) {
                Ok(served) => {
                    cx.open_url(served.url());
                    browser = Some(served);
                }
                Err(error) => {
                    tracing::warn!("rest_captcha: loopback page could not start: {error}");
                    note = Some(format!(
                        "Verification page could not start ({error}). Click Open in Browser to retry."
                    ));
                }
            }
        }
        let poll = (!cfg!(test) && !crate::storage::is_capture_run()).then(|| {
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(100))
                        .await;
                    let cont = this.update(cx, |this, cx| this.poll_rest_captcha(cx));
                    if !matches!(cont, Ok(true)) {
                        return;
                    }
                }
            })
        });
        self.rest_captcha = Some(RestCaptchaState {
            challenge,
            pending,
            browser,
            _poll: poll,
            retry_note: note,
        });
        cx.notify();
    }

    fn poll_rest_captcha(&mut self, cx: &mut Context<Self>) -> bool {
        let events: Vec<CaptchaEvent> = {
            let Some(state) = self.rest_captcha.as_ref() else {
                return false;
            };
            state
                .browser
                .as_ref()
                .map_or_else(Vec::new, |browser| browser.poll())
        };
        for event in events {
            match event {
                CaptchaEvent::Solved(token) => {
                    let Some(state) = self.rest_captcha.take() else {
                        return false;
                    };
                    let captcha = dc_http::CaptchaHeaders {
                        key: token,
                        rqtoken: state.challenge.rqtoken,
                        session_id: state.challenge.session_id,
                    };
                    let _ = self.requests.send(Request::RestWithCaptcha {
                        key: Some(state.pending.key),
                        method: state.pending.method,
                        route: state.pending.route,
                        body: state.pending.body,
                        captcha,
                    });
                    cx.notify();
                    return false;
                }
                CaptchaEvent::Expired => {
                    if let Some(state) = self.rest_captcha.as_mut() {
                        state.browser = None;
                        state.retry_note = Some(
                            "Verification expired. Click \"Open in Browser\" to try again."
                                .to_owned(),
                        );
                    }
                    cx.notify();
                }
                CaptchaEvent::Failed => {
                    if let Some(state) = self.rest_captcha.as_mut() {
                        state.browser = None;
                        state.retry_note = Some(
                            "Verification failed to load. Click \"Open in Browser\" to try again."
                                .to_owned(),
                        );
                    }
                    cx.notify();
                }
                CaptchaEvent::Rendered | CaptchaEvent::ScriptLoaded | CaptchaEvent::Challenge(_) => {
                }
            }
        }
        true
    }

    fn reopen_rest_captcha_in_browser(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.rest_captcha.as_mut() else {
            return;
        };
        if let Some(browser) = &state.browser {
            cx.open_url(browser.url());
            return;
        }
        if !cfg!(test) && !crate::storage::is_capture_run() {
            match BrowserCaptcha::serve(
                &state.challenge.sitekey,
                state.challenge.rqdata.as_deref(),
                state.challenge.serve_invisible,
            ) {
                Ok(served) => {
                    state.retry_note = None;
                    cx.open_url(served.url());
                    state.browser = Some(served);
                }
                Err(error) => {
                    tracing::warn!("rest_captcha: loopback page could not start: {error}");
                    state.retry_note = Some(format!(
                        "Verification page could not start ({error})."
                    ));
                }
            }
        }
        cx.notify();
    }

    pub(super) fn cancel_rest_captcha_silent(&mut self) -> bool {
        let Some(state) = self.rest_captcha.take() else {
            return false;
        };
        match &state.pending.context {
            CaptchaContext::QuestClaim { quest_id } => {
                self.quests.pending_claims.remove(quest_id);
                if matches!(
                    self.quest_reward_modal,
                    Some(super::quest_reward_modal::QuestRewardModalState::Loading {
                        quest_id: ref qid
                    }) if qid == quest_id
                ) {
                    self.quest_reward_modal = None;
                }
            }
            CaptchaContext::QuestBountyClaim { bounty_id } => {
                self.quests.pending_bounty_claims.remove(bounty_id);
            }
            CaptchaContext::QuestEnroll { quest_id } => {
                self.quests.pending_enrolls.remove(quest_id);
            }
        }
        true
    }

    pub(super) fn cancel_rest_captcha(&mut self, cx: &mut Context<Self>) -> bool {
        let closed = self.cancel_rest_captcha_silent();
        if closed {
            cx.notify();
        }
        closed
    }

    pub(super) fn rest_captcha_layer(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let state = self.rest_captcha.as_ref()?;
        let retry_note = state.retry_note.clone();
        Some(
            deferred(
                div()
                    .id("rest-captcha-backdrop")
                    .occlude()
                    .absolute()
                    .inset_0()
                    .bg(rgba(0x000000b3))
                    .flex()
                    .items_center()
                    .justify_center()
                    .p(px(24.))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cancel_rest_captcha(cx);
                    }))
                    .child(
                        div()
                            .id("rest-captcha-modal")
                            .w(px(440.))
                            .rounded(px(12.))
                            .border_1()
                            .border_color(color("--border-subtle"))
                            .bg(color("--background-surface-high"))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .child(
                                div()
                                    .px(px(24.))
                                    .pt(px(20.))
                                    .pb(px(12.))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(12.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(20.))
                                            .line_height(px(24.))
                                            .font_weight(FontWeight(700.))
                                            .text_color(color("--text-strong"))
                                            .child("Wait! Are you human?"),
                                    )
                                    .child(
                                        div()
                                            .id("rest-captcha-close")
                                            .flex_none()
                                            .size(px(32.))
                                            .rounded(px(6.))
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(icon("modal_close", 18., "--icon-subtle"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.cancel_rest_captcha(cx);
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .px(px(24.))
                                    .pb(px(20.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(10.))
                                    .child(
                                        div()
                                            .text_size(px(14.))
                                            .line_height(px(20.))
                                            .text_color(color("--text-default"))
                                            .child(
                                                "Please confirm you're not a robot. Complete the verification in your browser, then return to Gravecord.",
                                            ),
                                    )
                                    .when_some(retry_note, |body, note| {
                                        body.child(
                                            div()
                                                .text_size(px(13.))
                                                .line_height(px(18.))
                                                .text_color(color("--text-feedback-warning"))
                                                .child(note),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .px(px(24.))
                                    .py(px(14.))
                                    .bg(color("--background-base-lower"))
                                    .border_t_1()
                                    .border_color(color("--border-subtle"))
                                    .flex()
                                    .items_center()
                                    .justify_end()
                                    .gap(px(10.))
                                    .child(
                                        div()
                                            .id("rest-captcha-cancel")
                                            .cursor_pointer()
                                            .px(px(16.))
                                            .h(px(36.))
                                            .rounded(px(6.))
                                            .bg(color("--control-secondary-background-default"))
                                            .hover(|s| {
                                                s.bg(color("--control-secondary-background-hover"))
                                            })
                                            .flex()
                                            .items_center()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight(600.))
                                            .text_color(color("--text-strong"))
                                            .child("Cancel")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.cancel_rest_captcha(cx);
                                            })),
                                    )
                                    .child(
                                        div()
                                            .id("rest-captcha-open-browser")
                                            .cursor_pointer()
                                            .px(px(18.))
                                            .h(px(36.))
                                            .rounded(px(6.))
                                            .bg(color("--control-primary-background-default"))
                                            .hover(|s| {
                                                s.bg(color("--control-primary-background-hover"))
                                            })
                                            .flex()
                                            .items_center()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight(600.))
                                            .text_color(color("--white"))
                                            .child("Open in Browser")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.reopen_rest_captcha_in_browser(cx);
                                            })),
                                    ),
                            ),
                    ),
            )
            .with_priority(4)
            .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_captcha_response_extracts_hcaptcha_400_and_retry_flag() {
        let first = json!({
            "ok": false,
            "status": 400,
            "body": {
                "captcha_key": ["captcha-required"],
                "captcha_service": "hcaptcha",
                "captcha_sitekey": "sitekey-123",
                "captcha_rqdata": "rqdata-abc",
                "captcha_rqtoken": "rqtoken-xyz",
                "captcha_session_id": "sess-999"
            }
        });
        let (challenge, invalid) = parse_captcha_response(&first).expect("valid challenge");
        assert!(!invalid);
        assert_eq!(challenge.service, "hcaptcha");
        assert_eq!(challenge.sitekey, "sitekey-123");
        assert_eq!(challenge.rqdata.as_deref(), Some("rqdata-abc"));
        assert_eq!(challenge.rqtoken.as_deref(), Some("rqtoken-xyz"));
        assert_eq!(challenge.session_id.as_deref(), Some("sess-999"));

        let retry = json!({
            "ok": false,
            "status": 400,
            "body": {
                "captcha_key": ["invalid-response"],
                "captcha_service": "hcaptcha",
                "captcha_sitekey": "sitekey-123"
            }
        });
        let (_, invalid_retry) = parse_captcha_response(&retry).expect("valid retry challenge");
        assert!(invalid_retry);

        let non_captcha_400 = json!({
            "ok": false,
            "status": 400,
            "body": { "message": "Invalid Form Body", "code": 50035 }
        });
        assert!(parse_captcha_response(&non_captcha_400).is_none());

        let wrong_status = json!({
            "ok": false,
            "status": 403,
            "body": first["body"].clone()
        });
        assert!(parse_captcha_response(&wrong_status).is_none());
    }

    #[test]
    fn extract_rest_error_message_reads_message_nested_errors_and_status_code() {
        let with_msg = json!({
            "ok": false,
            "status": 400,
            "body": { "message": "Quest reward expired" }
        });
        assert_eq!(
            extract_rest_error_message(&with_msg, "Fallback"),
            "Quest reward expired"
        );

        let nested = json!({
            "ok": false,
            "status": 400,
            "body": {
                "errors": {
                    "platform": {
                        "_errors": [{ "code": "BASE_TYPE_CHOICES", "message": "Value must be one of (0, 4)." }]
                    }
                }
            }
        });
        assert_eq!(
            extract_rest_error_message(&nested, "Fallback"),
            "Value must be one of (0, 4)."
        );

        let code_only = json!({
            "ok": false,
            "status": 403,
            "body": { "code": 50001 }
        });
        assert_eq!(
            extract_rest_error_message(&code_only, "Fallback"),
            "Fallback (HTTP 403, code 50001)"
        );

        let transport = json!({ "ok": false, "status": 0, "body": null });
        assert_eq!(extract_rest_error_message(&transport, "Fallback"), "Fallback");
    }
}
