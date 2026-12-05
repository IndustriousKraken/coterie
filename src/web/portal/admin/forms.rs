//! Shared plumbing for the admin multipart forms (events, announcements).
//!
//! A submission is handled in two steps so a failure never costs the
//! admin what they typed: [`SubmittedForm`] keeps every field exactly as
//! it arrived, and each form's own typed validation runs afterwards over
//! those raw strings, collecting messages in [`FormErrors`].

use std::{
    collections::HashMap,
    fmt::{Debug, Display},
    str::FromStr,
};

use askama::Template;
use axum::{
    extract::Multipart,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    integrations::public_site::PublicSiteOutcome,
    service::basic_type_service::BasicTypeService,
    web::{
        templates::{BaseContext, HtmlTemplate},
        uploads::{delete_if_upload, save_uploaded_file},
    },
};

const IMAGE_FIELD: &str = "image";
const CSRF_FIELD: &str = "csrf_token";
/// The secondary submit button of the "new" forms: keep what is there
/// as an incomplete draft instead of creating the item.
const SAVE_DRAFT_FIELD: &str = "save_draft";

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

    /// True when the body broke off before a single field or image
    /// arrived — there is nothing in it worth keeping as a draft.
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.image_url.is_none()
    }

    /// The admin pressed "Save as incomplete draft" rather than the
    /// create button.
    pub fn wants_draft(&self) -> bool {
        self.checked(SAVE_DRAFT_FIELD)
    }

    /// `errors` as recorded on a draft made from this submission. A
    /// draft keeps the uploaded image, so the only image advice left to
    /// give is for a transfer that may have dropped one.
    pub fn draft_errors(&self, mut errors: Vec<String>) -> Vec<String> {
        if self.interrupted && self.image_url.is_none() {
            errors.push(IMAGE_MAYBE_LOST.to_string());
        }
        errors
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

    /// The type a form's `<select>` submitted, as the pair an event or
    /// announcement stores: the configured type's id, and the value of
    /// the legacy enum column `L`, which `to_legacy` derives from the
    /// type's slug. That column is NOT NULL and is still what the member
    /// portal and the public API read, so it has to hold the nearest
    /// thing; the id is the admin's actual choice.
    ///
    /// A value that is not the id of one of `options` is an error —
    /// there is no default type to fall back to without discarding the
    /// choice.
    ///
    /// `stored` is what an item being edited already has. An item saved
    /// before type ids were recorded may be submitted with no type and
    /// keeps what it has; so does the legacy value of an item whose type
    /// is unchanged.
    pub fn stored_type<L: Clone>(
        &mut self,
        label: &str,
        raw: &str,
        options: &[TypeOption],
        stored: Option<(Option<Uuid>, &L)>,
        to_legacy: impl FnOnce(&str) -> L,
    ) -> Option<(L, Option<Uuid>)> {
        if raw.trim().is_empty() {
            if let Some((None, legacy)) = stored {
                return Some((legacy.clone(), None));
            }
        }
        let raw = self.required(label, raw)?.trim();
        let chosen = raw
            .parse::<Uuid>()
            .ok()
            .and_then(|id| options.iter().find(|option| option.id == id));
        let Some(chosen) = chosen else {
            self.push(format!("{} is not one of the configured types", label));
            return None;
        };
        let legacy = match stored {
            Some((Some(id), legacy)) if id == chosen.id => legacy.clone(),
            _ => to_legacy(&chosen.slug),
        };
        Some((legacy, Some(chosen.id)))
    }
}

/// One configured event or announcement type, as a `<select>` option.
#[derive(Clone)]
pub struct TypeOption {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
}

impl TypeOption {
    /// Whether `value` — what a form or a list filter holds for the
    /// type — names this option.
    pub fn is_selected(&self, value: &str) -> bool {
        self.id.to_string() == value
    }
}

/// The types an admin may pick: every active one, plus `current` — the
/// type an item being edited already has — even when it has since been
/// deactivated, so saving an unrelated change does not silently move the
/// item to another type.
pub async fn type_options(service: &BasicTypeService, current: Option<Uuid>) -> Vec<TypeOption> {
    service
        .list(true)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|t| t.is_active || Some(t.id) == current)
        .map(|t| TypeOption {
            id: t.id,
            name: t.name,
            slug: t.slug,
        })
        .collect()
}

/// Display names of every configured type, deactivated ones included,
/// for labelling saved items in a list.
pub struct TypeNames(HashMap<Uuid, String>);

impl TypeNames {
    pub async fn load(service: &BasicTypeService) -> Self {
        Self(
            service
                .list(true)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|t| (t.id, t.name))
                .collect(),
        )
    }

    /// What an item's type is called: its configured type's name, or
    /// the legacy enum's for an item saved before types were recorded.
    pub fn label(&self, type_id: Option<Uuid>, legacy: &impl Debug) -> String {
        type_id
            .and_then(|id| self.0.get(&id).cloned())
            .unwrap_or_else(|| format!("{:?}", legacy))
    }
}

/// Whether an item passes a list's type filter. The filter holds a
/// configured type's id; a legacy enum name still matches, so links
/// saved before the lists filtered by id keep working.
pub fn matches_type_filter(filter: &str, type_id: Option<Uuid>, legacy: &impl Debug) -> bool {
    match filter.parse::<Uuid>() {
        Ok(id) => type_id == Some(id),
        Err(_) => format!("{:?}", legacy) == filter,
    }
}

/// A saved item's type as its detail page shows it.
pub struct SavedType {
    /// The display name, for the sidebar.
    pub name: String,
    /// The option the type `<select>` starts on. Empty for an item saved
    /// before types were recorded whose legacy value matches no
    /// configured type: the form then offers "keep as is" first.
    pub selected: String,
    /// The legacy enum name, which labels that "keep as is" option.
    pub legacy: String,
}

impl SavedType {
    /// `options` must include the item's own type — see [`type_options`].
    pub fn new(options: &[TypeOption], type_id: Option<Uuid>, legacy: &impl Debug) -> Self {
        let legacy = format!("{:?}", legacy);
        let configured = type_id.and_then(|id| options.iter().find(|option| option.id == id));
        // An item from before types were recorded starts on the
        // configured type that plainly is its legacy one, if there is one.
        let selected = type_id.or_else(|| {
            options
                .iter()
                .find(|option| option.slug.eq_ignore_ascii_case(&legacy))
                .map(|option| option.id)
        });
        Self {
            name: configured.map_or_else(|| legacy.clone(), |option| option.name.clone()),
            selected: selected.map(|id| id.to_string()).unwrap_or_default(),
            legacy,
        }
    }
}

/// Send the browser to `to` after a successful POST. An HTMX request
/// gets `HX-Redirect`: answered with a plain 303, HTMX follows it inside
/// the XHR and swaps the destination page into the element that posted.
pub fn redirect(headers: &HeaderMap, to: &str) -> Response {
    if headers.contains_key("HX-Request") {
        ([("HX-Redirect", to.to_string())], ()).into_response()
    } else {
        Redirect::to(to).into_response()
    }
}

/// What a detail page was just redirected to after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Saved {
    Created,
    Updated,
    Published,
    Unpublished,
}

impl Saved {
    const ALL: [Saved; 4] = [
        Saved::Created,
        Saved::Updated,
        Saved::Published,
        Saved::Unpublished,
    ];

    fn flag(self) -> &'static str {
        match self {
            Saved::Created => "1",
            Saved::Updated => "updated",
            Saved::Published => "published",
            Saved::Unpublished => "unpublished",
        }
    }
}

/// The flags a detail page reads after a save redirected to it:
/// `?saved=` (what happened), `&site=` (what the companion public site
/// was told) and `&future=` (how many later occurrences an edit also
/// changed). Fixed flags and a number rather than a message, so nothing
/// from the query string is ever rendered.
#[derive(Debug, Deserialize)]
pub struct SavedQuery {
    saved: Option<String>,
    site: Option<String>,
    future: Option<String>,
}

impl SavedQuery {
    pub const SUFFIX: &'static str = "?saved=1";

    pub fn outcome(&self) -> Option<Saved> {
        let flag = self.saved.as_deref()?;
        Saved::ALL.into_iter().find(|saved| saved.flag() == flag)
    }

    /// `Some(true)` when the public site was told, `Some(false)` when
    /// telling it failed, `None` when nothing was attempted.
    pub fn public_site_updated(&self) -> Option<bool> {
        match self.site.as_deref() {
            Some("sent") => Some(true),
            Some("failed") => Some(false),
            _ => None,
        }
    }

    pub fn future_occurrences(&self) -> Option<u64> {
        self.future.as_deref()?.parse().ok()
    }
}

/// `detail_url` with the flags [`SavedQuery`] reads back.
pub fn saved_url(
    detail_url: &str,
    saved: Saved,
    public_site: &PublicSiteOutcome,
    future_occurrences: Option<u64>,
) -> String {
    let mut url = format!("{}?saved={}", detail_url, saved.flag());
    match public_site {
        PublicSiteOutcome::Sent => url.push_str("&site=sent"),
        PublicSiteOutcome::Failed(_) => url.push_str("&site=failed"),
        PublicSiteOutcome::NotAttempted => {}
    }
    if let Some(count) = future_occurrences {
        url.push_str(&format!("&future={}", count));
    }
    url
}

/// A banner stating who can see a saved item. `hidden` marks an item no
/// member or visitor can see yet, which the page renders as a warning.
pub struct VisibilityNotice {
    pub hidden: bool,
    pub text: String,
}

/// The banners a detail page shows at the top: who can see the item,
/// and whether the companion public site missed the last change.
#[derive(Default)]
pub struct SavedBanners {
    pub notice: Option<VisibilityNotice>,
    /// Set when the save succeeded here but the public site could not be
    /// told. The cause is in the server log, and the page's own "Resend
    /// to public site" control reports it in full on a retry.
    pub public_site_failed: bool,
}

impl SavedBanners {
    /// `notice`, with a sentence appended when the public site took the
    /// change.
    pub fn new(mut notice: Option<VisibilityNotice>, public_site_updated: Option<bool>) -> Self {
        if let (Some(notice), Some(true)) = (notice.as_mut(), public_site_updated) {
            notice.text.push_str(" The public site was updated.");
        }
        Self {
            notice,
            public_site_failed: public_site_updated == Some(false),
        }
    }
}

/// What a "not found" page says about the thing its URL named.
pub struct Missing {
    /// The thing, as the page heading names it: "Event".
    pub what: &'static str,
    pub detail: &'static str,
    /// The list it would have been in.
    pub back_href: &'static str,
    pub back_label: &'static str,
}

pub const MISSING_EVENT: Missing = Missing {
    what: "Event",
    detail: "It may have been deleted, or the link may be wrong.",
    back_href: "/portal/admin/events",
    back_label: "Back to events",
};

pub const MISSING_ANNOUNCEMENT: Missing = Missing {
    what: "Announcement",
    detail: "It may have been deleted, or the link may be wrong.",
    back_href: "/portal/admin/announcements",
    back_label: "Back to announcements",
};

#[derive(Template)]
#[template(path = "admin/not_found.html")]
struct NotFoundTemplate {
    base: BaseContext,
    what: &'static str,
    detail: &'static str,
    back_href: &'static str,
    back_label: &'static str,
}

/// A 404 in the site layout for an admin page whose id is malformed or
/// names nothing.
pub fn not_found(base: BaseContext, missing: &Missing) -> Response {
    (
        StatusCode::NOT_FOUND,
        HtmlTemplate(NotFoundTemplate {
            base,
            what: missing.what,
            detail: missing.detail,
            back_href: missing.back_href,
            back_label: missing.back_label,
        }),
    )
        .into_response()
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
