//! Incomplete drafts of the admin "new event" / "new announcement"
//! forms: save, update, promote, delete — each audited here so no
//! handler can skip it.
//!
//! A draft may own an uploaded image. This service decides when that
//! file is no longer wanted and hands the path back; the caller removes
//! it from disk (the uploads root is web-layer configuration). A path is
//! only ever handed back after checking that no saved event or
//! announcement points at it.

use std::sync::Arc;

use uuid::Uuid;

use crate::{
    domain::{FormDraft, FormDraftContent, FormDraftCounts, FormDraftKind},
    error::Result,
    repository::FormDraftRepository,
    service::audit_service::AuditService,
};

const ENTITY: &str = "form_draft";

/// Result of saving over an existing draft.
pub struct DraftUpdate {
    pub draft: FormDraft,
    /// The draft's previous image, when the update dropped or replaced
    /// it and nothing else uses the file.
    pub orphaned_image: Option<String>,
}

pub struct FormDraftService {
    repo: Arc<dyn FormDraftRepository>,
    audit_service: Arc<AuditService>,
}

impl FormDraftService {
    pub fn new(repo: Arc<dyn FormDraftRepository>, audit_service: Arc<AuditService>) -> Self {
        Self {
            repo,
            audit_service,
        }
    }

    pub async fn find(&self, kind: FormDraftKind, id: Uuid) -> Result<Option<FormDraft>> {
        self.repo.find(kind, id).await
    }

    pub async fn list(&self, kind: FormDraftKind) -> Result<Vec<FormDraft>> {
        self.repo.list(kind).await
    }

    pub async fn counts(&self) -> Result<FormDraftCounts> {
        self.repo.counts().await
    }

    pub async fn save_new(
        &self,
        actor_id: Uuid,
        kind: FormDraftKind,
        content: FormDraftContent,
    ) -> Result<FormDraft> {
        let draft = self.repo.create(kind, actor_id, content).await?;
        self.audit(actor_id, "save_form_draft", &draft, kind.as_str())
            .await;
        Ok(draft)
    }

    /// Save `content` over draft `id`. `None` when that draft no longer
    /// exists; nothing is written in that case.
    pub async fn update(
        &self,
        actor_id: Uuid,
        kind: FormDraftKind,
        id: Uuid,
        content: FormDraftContent,
    ) -> Result<Option<DraftUpdate>> {
        let previous_image = self
            .repo
            .find(kind, id)
            .await?
            .and_then(|draft| draft.image_url);
        let Some(draft) = self.repo.update(kind, id, content).await? else {
            return Ok(None);
        };
        self.audit(actor_id, "update_form_draft", &draft, kind.as_str())
            .await;

        let dropped = previous_image.filter(|old| draft.image_url.as_ref() != Some(old));
        let orphaned_image = self.unused(dropped).await;
        Ok(Some(DraftUpdate {
            draft,
            orphaned_image,
        }))
    }

    /// Remove a draft whose content has just been saved as the real
    /// event or announcement `created_id`. Hands back the draft's image
    /// when the created item did not take it over.
    pub async fn promoted(
        &self,
        actor_id: Uuid,
        kind: FormDraftKind,
        id: Uuid,
        created_id: Uuid,
    ) -> Result<Option<String>> {
        let Some(draft) = self.repo.delete(kind, id).await? else {
            return Ok(None);
        };
        self.audit(
            actor_id,
            "promote_form_draft",
            &draft,
            &format!("{}:{}", kind.as_str(), created_id),
        )
        .await;
        Ok(self.unused(draft.image_url).await)
    }

    /// Delete a draft. `None` when there was no such draft; otherwise
    /// the image file to remove, if it had one nothing else uses.
    pub async fn delete(
        &self,
        actor_id: Uuid,
        kind: FormDraftKind,
        id: Uuid,
    ) -> Result<Option<Option<String>>> {
        let Some(draft) = self.repo.delete(kind, id).await? else {
            return Ok(None);
        };
        self.audit(actor_id, "delete_form_draft", &draft, kind.as_str())
            .await;
        Ok(Some(self.unused(draft.image_url).await))
    }

    /// `image` unless a saved event or announcement points at it. A
    /// lookup that fails keeps the file: a stray upload is recoverable,
    /// a deleted one that a live item references is not.
    async fn unused(&self, image: Option<String>) -> Option<String> {
        let image = image?;
        match self.repo.image_in_use(&image).await {
            Ok(false) => Some(image),
            Ok(true) => None,
            Err(e) => {
                tracing::error!("could not check whether {} is in use: {}", image, e);
                None
            }
        }
    }

    async fn audit(&self, actor_id: Uuid, action: &str, draft: &FormDraft, detail: &str) {
        self.audit_service
            .log(
                Some(actor_id),
                action,
                ENTITY,
                &draft.id.to_string(),
                None,
                Some(detail),
                None,
            )
            .await;
    }
}
