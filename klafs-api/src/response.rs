//! Interpretation of Klafs server responses
//!
//! The server reports most failures with HTTP 200, in one of these forms:
//!
//! - JSON with `Success: false` and an HTML-encoded `ErrorMessage`
//! - JSON with `LoginRequired: true` when the session has expired
//! - the HTML login page, also when the session has expired
//!
//! These envelope fields are PascalCase while the status fields next to them are camelCase, so
//! they are looked up ignoring case.

use reqwest::StatusCode;
use scraper::{Html, Selector};
use serde_json::Value;

use crate::error::{KlafsError, Result};

/// A complete server response
#[derive(Debug)]
pub(crate) struct Response {
    pub status: StatusCode,
    pub body: String,
}

impl Response {
    /// Check the response to a command such as `StartCabin`
    ///
    /// Succeeds only if the server confirmed the command. These commands control a heater, so a
    /// response that cannot be understood is an error and never a success.
    pub fn check_command(&self) -> Result<()> {
        let json = self.check_json()?;

        match flag(&json, "Success") {
            Some(true) => Ok(()),
            _ => Err(KlafsError::UnexpectedResponse {
                message: "Klafs did not confirm the command. Check the state of the sauna."
                    .to_string(),
            }),
        }
    }

    /// Check a JSON response for errors and return its content
    pub fn check_json(&self) -> Result<Value> {
        self.check_page()?;

        let json = serde_json::from_str::<Value>(&self.body)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| KlafsError::UnexpectedResponse {
                message: "Klafs did not answer with JSON. Check the state of the sauna."
                    .to_string(),
            })?;

        if flag(&json, "LoginRequired") == Some(true) {
            return Err(KlafsError::SessionExpired);
        }
        if flag(&json, "Success") == Some(false) {
            return Err(self.classify_failure(&json));
        }

        Ok(json)
    }

    /// Check the HTTP status, and that the server did not answer with the login page
    pub fn check_page(&self) -> Result<()> {
        if matches!(
            self.status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) {
            return Err(KlafsError::SessionExpired);
        }
        if !self.status.is_success() {
            return Err(self.http_error());
        }
        // Only the page shown to logged-out users links to the login form
        if self.body.to_ascii_lowercase().contains("account/login") {
            return Err(KlafsError::SessionExpired);
        }
        Ok(())
    }

    /// Error for an unsuccessful HTTP status, without echoing a whole HTML error page
    pub fn http_error(&self) -> KlafsError {
        let message = serde_json::from_str::<Value>(&self.body)
            .ok()
            .and_then(|json| error_message(&json))
            .unwrap_or_else(|| {
                self.status
                    .canonical_reason()
                    .unwrap_or("Unknown error")
                    .to_string()
            });
        KlafsError::ApiError {
            status_code: self.status.as_u16(),
            message,
        }
    }

    /// Reason the server gave for rejecting a login, if it did
    pub fn login_rejection(&self) -> Option<String> {
        let document = Html::parse_document(&self.body);
        let errors = Selector::parse(".validation-summary-errors").expect("valid selector");

        let message = document
            .select(&errors)
            .map(|element| normalize_whitespace(&element.text().collect::<String>()))
            .find(|text| !text.is_empty());

        message.or_else(|| {
            ["Invalid login", "Ungültige Anmeldung"]
                .iter()
                .any(|phrase| self.body.contains(phrase))
                .then(|| "Invalid username or password".to_string())
        })
    }

    fn classify_failure(&self, json: &Value) -> KlafsError {
        let message = error_message(json)
            .unwrap_or_else(|| "Klafs reported a failure without a reason".to_string());
        let lower = message.to_lowercase();

        // The sauna only accepts a remote start after someone has checked the cabin
        if lower.contains("sicherheitskontrolle") || lower.contains("security check") {
            return KlafsError::SafetyCheckRequired { message };
        }

        let mentions_pin = lower
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| word == "pin");
        let is_rejected = ["invalid", "incorrect", "wrong", "ungültig", "falsch"]
            .iter()
            .any(|word| lower.contains(word));
        if mentions_pin && is_rejected {
            return KlafsError::InvalidPin;
        }

        KlafsError::ApiError {
            status_code: self.status.as_u16(),
            message,
        }
    }
}

/// Whether a login rejection says that the account is locked
pub(crate) fn is_account_locked(message: &str) -> bool {
    let lower = message.to_lowercase();
    ["gesperrt", "locked", "blocked"]
        .iter()
        .any(|word| lower.contains(word))
}

fn field<'a>(json: &'a Value, name: &str) -> Option<&'a Value> {
    json.as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

fn flag(json: &Value, name: &str) -> Option<bool> {
    field(json, name)?.as_bool()
}

/// The server's error message as plain text
///
/// `ErrorMessageHeader` is ignored: it is a generic "Fehler" that is sent on success too.
fn error_message(json: &Value) -> Option<String> {
    ["ErrorMessage", "Message"]
        .iter()
        .filter_map(|name| field(json, name)?.as_str())
        .map(html_to_text)
        .find(|message| !message.is_empty())
}

/// Decode HTML entities (`&#252;`) and drop tags
fn html_to_text(html: &str) -> String {
    let fragment = Html::parse_fragment(html);
    normalize_whitespace(&fragment.root_element().text().collect::<String>())
}

fn normalize_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(body: &str) -> Response {
        Response {
            status: StatusCode::OK,
            body: body.to_string(),
        }
    }

    #[test]
    fn command_needs_explicit_success() {
        assert!(
            ok(r#"{"Success":true,"ErrorMessageHeader":"Fehler","ErrorMessage":""}"#)
                .check_command()
                .is_ok()
        );
        assert!(ok(r#"{"success":true}"#).check_command().is_ok());

        for body in [
            "",
            "OK",
            "null",
            "[]",
            "{}",
            r#"{"Success":null}"#,
            "<html></html>",
        ] {
            assert!(
                matches!(
                    ok(body).check_command(),
                    Err(KlafsError::UnexpectedResponse { .. })
                ),
                "{body:?} must not count as success"
            );
        }
    }

    #[test]
    fn expired_session_is_recognised_in_every_form() {
        for body in [
            r#"{"LoginRequired":true,"Success":false}"#,
            r#"{"loginRequired":true}"#,
            r#"<form action="/Account/Login?ReturnUrl=%2FSaunaApp" method="post"></form>"#,
        ] {
            assert!(
                matches!(ok(body).check_command(), Err(KlafsError::SessionExpired)),
                "{body:?}"
            );
        }
    }

    #[test]
    fn failure_message_is_decoded() {
        let result = ok(r#"{"Success":false,"ErrorMessage":"Bitte T&#252;r schlie&#223;en"}"#)
            .check_command();
        let Err(KlafsError::ApiError { message, .. }) = result else {
            panic!("expected ApiError, got {result:?}");
        };
        assert_eq!(message, "Bitte Tür schließen");
    }

    #[test]
    fn safety_check_is_its_own_error() {
        for text in [
            "Die Sicherheitskontrolle wurde nicht durchgef&#252;hrt",
            "The security check has not been done",
        ] {
            let body = format!(r#"{{"Success":false,"ErrorMessage":"{text}"}}"#);
            assert!(matches!(
                ok(&body).check_command(),
                Err(KlafsError::SafetyCheckRequired { .. })
            ));
        }
    }

    #[test]
    fn only_a_rejected_pin_is_an_invalid_pin() {
        let check = |text: &str| {
            ok(&format!(r#"{{"Success":false,"ErrorMessage":"{text}"}}"#)).check_command()
        };
        assert!(matches!(check("PIN invalid"), Err(KlafsError::InvalidPin)));
        assert!(matches!(
            check("Die PIN ist ung&#252;ltig"),
            Err(KlafsError::InvalidPin)
        ));
        assert!(matches!(
            check("Invalid mapping"),
            Err(KlafsError::ApiError { .. })
        ));
    }

    #[test]
    fn http_error_does_not_echo_the_page() {
        let response = Response {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            body: "<html><body>stack trace</body></html>".to_string(),
        };
        let Err(KlafsError::ApiError {
            status_code,
            message,
        }) = response.check_command()
        else {
            panic!("expected ApiError");
        };
        assert_eq!(
            (status_code, message.as_str()),
            (500, "Internal Server Error")
        );
    }

    #[test]
    fn login_rejection_uses_the_servers_message() {
        let page = ok(
            r#"<div class="validation-summary-errors" data-valmsg-summary="true"><ul><li> Das Konto ist gesperrt &#252;</li></ul></div>"#,
        );
        let message = page.login_rejection().unwrap();
        assert_eq!(message, "Das Konto ist gesperrt ü");
        assert!(is_account_locked(&message));

        let untouched = r#"<div class="validation-summary-valid"><ul><li></li></ul></div>"#;
        assert_eq!(ok(untouched).login_rejection(), None);
    }
}
