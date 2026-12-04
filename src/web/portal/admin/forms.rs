//! Shared plumbing for the admin multipart forms (events, announcements).
//!
//! A submission is handled in two steps so a failure never costs the
//! admin what they typed: [`SubmittedForm`] keeps every field exactly as
//! it arrived, and each form's own typed validation runs afterwards over
//! those raw strings, collecting messages in [`FormErrors`].

use std::{fmt::Display, str::FromStr};

use askama::Template;
use axum::{
    extract::Multipart,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::Deserialize;

use crate::web::{
    templates::HtmlTemplate,
    uploads::{delete_if_upload, save_uploaded_file},
};

const IMAGE_FIELD: &str = "image";
const CSRF_FIELD: &str = "csrf_token";

const INTERRUPTED: &str =
    "The upload was interrupted or too large, so the form did not arrive complete";
const IMAGE_NOT_KEPT: &str = "The image you attached was not kept. Select it again before saving.";
const IMAGE_MAYBE_LOST: &str = "If you attached an image, select it again before saving.";

/// A multipart admin form as it arrived.
///
/// Reading never fails outright: a body that stops early or an image the
/// uploader rejects is recorded and reported by [`Self::read_errors`], so
/// the fields that did arrive survive to be shown again.
pub struct SubmittedForm {
    fields: Vec<(String, String)>,
    image_url: Option<String>,
    image_attached: bool,
    upload_error: Option<String>,
    interrupted: bool,
}

impl SubmittedForm {
    /// Drain `multipart`, saving an attached image into `uploads_dir`.
    /// The caller owns that file from here on: unless a record ends up
    /// pointing at [`Self::image_url`], it must call
    /// [`Self::discard_image`] or the file is orphaned.
    pub async fn read(multipart: &mut Multipart, uploads_dir: &str) -> Self {
        let mut form = Self {
            fields: Vec::new(),
            image_url: None,
            image_attached: false,
            upload_error: None,
            interrupted: false,
        };

        loop {
            let field = match multipart.next_field().await {
                Ok(Some(field)) => field,
                Ok(None) => break,
                Err(_) => {
                    form.interrupted = true;
                    break;
                }
            };
            let name = field.name().unwrap_or_default().to_string();
            let filename = field.file_name().map(str::to_string);

            let Some(filename) = filename else {
                match field.text().await {
                    Ok(value) if name != CSRF_FIELD => form.fields.push((name, value)),
                    Ok(_) => {}
                    Err(_) => {
                        form.interrupted = true;
                        break;
                    }
                }
                continue;
            };

            // A file input left empty still sends a part, with an empty
            // filename and no bytes.
            let is_image = name == IMAGE_FIELD && !filename.is_empty();
            form.image_attached |= is_image;
            let data = match field.bytes().await {
                Ok(data) => data,
                Err(_) => {
                    form.interrupted = true;
                    break;
                }
            };
            if !is_image || data.is_empty() {
                continue;
            }
            match save_uploaded_file(uploads_dir, &filename, &data).await {
                Ok(path) => {
                    let replaced = form.image_url.replace(path);
                    delete_if_upload(uploads_dir, replaced.as_deref()).await;
                }
                Err(e) => form.upload_error = Some(format!("Error uploading image: {}", e)),
            }
        }

        form
    }

    /// The submitted value of `name`, or `""` when the field is absent.
    pub fn text(&self, name: &str) -> &str {
        self.fields
            .iter()
            .rev()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value.as_str())
            .unwrap_or_default()
    }

    /// Every submitted value of `name` — one per ticked box of a checkbox
    /// group.
    pub fn all(&self, name: &str) -> Vec<String> {
        self.fields
            .iter()
            .filter(|(field, _)| field == name)
            .map(|(_, value)| value.clone())
            .collect()
    }

    /// An unticked checkbox sends no field at all, so presence is the
    /// answer.
    pub fn checked(&self, name: &str) -> bool {
        self.fields.iter().any(|(field, _)| field == name)
    }

    /// Problems with the transfer itself, before any field is validated.
    pub fn read_errors(&self) -> Vec<String> {
        self.interrupted
            .then(|| INTERRUPTED.to_string())
            .into_iter()
            .chain(self.upload_error.clone())
            .collect()
    }

    /// Run one typed validation step, moving its messages into `errors`.
    /// Skipped for a form that arrived incomplete: the gaps would be
    /// reported as the admin's mistakes ("Title is required") when the
    /// only thing wrong is the transfer.
    pub fn validated<T>(
        &self,
        errors: &mut Vec<String>,
        validate: impl FnOnce() -> Result<T, Vec<String>>,
    ) -> Option<T> {
        if self.interrupted {
            return None;
        }
        validate().map_err(|e| errors.extend(e)).ok()
    }

    /// Stored path of the image this submission uploaded, if any.
    pub fn image_url(&self) -> Option<&str> {
        self.image_url.as_deref()
    }

    /// Delete the image saved by [`Self::read`]. For a submission that
    /// was not saved.
    pub async fn discard_image(&mut self, uploads_dir: &str) {
        delete_if_upload(uploads_dir, self.image_url.take().as_deref()).await;
    }

    /// What the form page shows when nothing was saved. Browsers cannot
    /// re-populate a file input, so an attached image has to be chosen
    /// again — unless the uploader rejected it, where its own error
    /// already says what to change.
    pub fn failure(&self, errors: Vec<String>) -> FormFailure {
        let image_note = if self.upload_error.is_some() {
            None
        } else if self.image_attached {
            Some(IMAGE_NOT_KEPT)
        } else if self.interrupted {
            Some(IMAGE_MAYBE_LOST)
        } else {
            None
        };
        FormFailure { errors, image_note }
    }
}

/// The error banner of a re-rendered form page.
pub struct FormFailure {
    pub errors: Vec<String>,
    pub image_note: Option<&'static str>,
}

/// A form page re-rendered because its submission was not saved.
pub fn unprocessable<T: Template>(page: T) -> Response {
    (StatusCode::UNPROCESSABLE_ENTITY, HtmlTemplate(page)).into_response()
}

/// Validation messages for one form, collected rather than returned on
/// the first failure so the admin fixes everything in one pass.
#[derive(Default)]
pub struct FormErrors(Vec<String>);

impl FormErrors {
    pub fn push(&mut self, message: impl Into<String>) {
        self.0.push(message.into());
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn into_messages(self) -> Vec<String> {
        self.0
    }

    /// `raw` when it holds more than whitespace.
    pub fn required<'a>(&mut self, label: &str, raw: &'a str) -> Option<&'a str> {
        if raw.trim().is_empty() {
            self.push(format!("{} is required", label));
            return None;
        }
        Some(raw)
    }

    /// An HTML `datetime-local` value (`YYYY-MM-DDTHH:MM`, optionally
    /// with seconds). Blank is `None` without an error.
    ///
    /// The result is the operator's naive wall-clock in a UTC container,
    /// which is how events and announcement schedules store their times;
    /// the row's frozen zone is what turns it into an instant. Do NOT
    /// make this a real timezone conversion.
    pub fn datetime(&mut self, label: &str, raw: &str) -> Option<DateTime<Utc>> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        let parsed = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M")
            .or_else(|_| NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S"));
        match parsed {
            Ok(naive) => Some(DateTime::from_naive_utc_and_offset(naive, Utc)),
            Err(_) => {
                self.push(format!("{} is not a valid date and time", label));
                None
            }
        }
    }

    /// A whole number. Blank is `None` without an error.
    pub fn number<T: FromStr>(&mut self, label: &str, raw: &str) -> Option<T> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        let parsed = raw.parse().ok();
        if parsed.is_none() {
            self.push(format!("{} must be a whole number", label));
        }
        parsed
    }

    /// Record a parser's own message against the field it came from.
    pub fn labelled<T, E: Display>(&mut self, label: &str, result: Result<T, E>) -> Option<T> {
        result
            .map_err(|e| self.push(format!("{}: {}", label, e)))
            .ok()
    }
}

/// `?saved=1` on a detail page: the admin was just redirected there by a
/// successful create. A fixed flag rather than a message, so nothing
/// from the query string is ever rendered.
#[derive(Debug, Deserialize)]
pub struct SavedQuery {
    saved: Option<String>,
}

impl SavedQuery {
    pub const SUFFIX: &'static str = "?saved=1";

    pub fn just_saved(&self) -> bool {
        self.saved.as_deref() == Some("1")
    }
}

/// A banner stating who can see a saved item. `hidden` marks an item no
/// member or visitor can see yet, which the page renders as a warning.
pub struct VisibilityNotice {
    pub hidden: bool,
    pub text: String,
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        extract::{FromRequest, Multipart},
        http::{header, Request},
    };

    use super::{FormErrors, SubmittedForm};

    const BOUNDARY: &str = "form-test-boundary";
    const PNG: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];

    fn text_part(name: &str, value: &str) -> Vec<u8> {
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        )
        .into_bytes()
    }

    fn file_part(name: &str, filename: &str, data: &[u8]) -> Vec<u8> {
        let mut part = format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"; \
             filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .into_bytes();
        part.extend_from_slice(data);
        part.extend_from_slice(b"\r\n");
        part
    }

    async fn read(parts: Vec<Vec<u8>>, terminated: bool, uploads_dir: &str) -> SubmittedForm {
        let mut body = parts.concat();
        if terminated {
            body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
        }
        let request = Request::builder()
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(Body::from(body))
            .unwrap();
        let mut multipart = Multipart::from_request(request, &()).await.unwrap();
        SubmittedForm::read(&mut multipart, uploads_dir).await
    }

    fn scratch_dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("coterie-forms-test-{}", uuid::Uuid::new_v4()))
    }

    #[tokio::test]
    async fn fields_survive_verbatim_and_csrf_is_dropped() {
        let form = read(
            vec![
                text_part("csrf_token", "secret"),
                text_part("title", "  Spring <Social>  "),
                text_part("days", "mon"),
                text_part("days", "wed"),
                text_part("rsvp_required", "true"),
                file_part("image", "", b""),
            ],
            true,
            "unused",
        )
        .await;

        assert_eq!(form.text("title"), "  Spring <Social>  ");
        assert_eq!(form.text("missing"), "");
        assert_eq!(form.all("days"), ["mon", "wed"]);
        assert!(form.checked("rsvp_required"));
        assert!(!form.checked("featured"));
        assert!(!form.checked("csrf_token"));
        assert!(form.read_errors().is_empty());
        assert!(form.failure(Vec::new()).image_note.is_none());
    }

    #[tokio::test]
    async fn a_truncated_body_is_reported_and_keeps_what_arrived() {
        let form = read(
            vec![text_part("title", "Kept"), text_part("location", "Cut off")],
            false,
            "unused",
        )
        .await;

        assert_eq!(form.text("title"), "Kept");
        assert_eq!(form.text("location"), "", "the field in flight is lost");
        let mut errors = form.read_errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("interrupted or too large"), "{errors:?}");
        let skipped = form.validated(&mut errors, || Err::<(), _>(vec!["never".to_string()]));
        assert!(skipped.is_none());
        assert_eq!(errors.len(), 1, "gaps are not reported as mistakes");
        assert!(form.failure(errors).image_note.is_some());
    }

    #[tokio::test]
    async fn a_saved_image_is_deleted_when_discarded() {
        let dir = scratch_dir();
        let uploads_dir = dir.to_str().unwrap();
        let mut form = read(
            vec![file_part("image", "poster.png", PNG)],
            true,
            uploads_dir,
        )
        .await;

        assert!(form.read_errors().is_empty());
        assert!(form.failure(Vec::new()).image_note.is_some());
        let saved = || std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(saved(), 1);

        assert!(form.image_url().is_some());
        form.discard_image(uploads_dir).await;
        assert_eq!(saved(), 0);
        assert!(form.image_url().is_none());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_rejected_image_is_an_error_and_saves_nothing() {
        let dir = scratch_dir();
        let uploads_dir = dir.to_str().unwrap();
        let form = read(
            vec![file_part("image", "notes.png", b"not an image")],
            true,
            uploads_dir,
        )
        .await;

        let errors = form.read_errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].starts_with("Error uploading image:"),
            "{errors:?}"
        );
        assert!(form.failure(errors).image_note.is_none());
        assert!(form.image_url().is_none());
        assert!(!dir.exists());
    }

    #[test]
    fn blank_optional_fields_are_none_without_an_error() {
        let mut errors = FormErrors::default();
        assert!(errors.datetime("End time", "  ").is_none());
        assert!(errors.number::<i32>("Max attendees", "").is_none());
        assert!(errors.is_empty());
    }

    #[test]
    fn datetime_accepts_both_datetime_local_shapes() {
        let mut errors = FormErrors::default();
        let short = errors.datetime("Start time", "2099-06-01T18:30").unwrap();
        let long = errors
            .datetime("Start time", "2099-06-01T18:30:00")
            .unwrap();
        assert_eq!(short, long);
        assert!(errors.is_empty());
    }

    #[test]
    fn every_problem_is_collected_with_its_field() {
        let mut errors = FormErrors::default();
        assert!(errors.required("Title", "   ").is_none());
        assert!(errors.datetime("Start time", "next tuesday").is_none());
        assert!(errors.number::<i32>("Max attendees", "lots").is_none());
        assert!(errors
            .labelled("Member price", Err::<i64, _>("Invalid price"))
            .is_none());

        assert_eq!(
            errors.into_messages(),
            [
                "Title is required",
                "Start time is not a valid date and time",
                "Max attendees must be a whole number",
                "Member price: Invalid price",
            ],
        );
    }
}
