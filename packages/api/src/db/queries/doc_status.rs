//! Derived document status.
//!
//! `driver_documents` stores one row per submitted version. Which of those rows
//! represents "the state of this document" is a decision that used to be made
//! independently at every read site, by filtering `is_active = TRUE`. That was
//! wrong in a specific and expensive way: the insert trigger clears `is_active`
//! on the previous row, so a driver re-uploading over an already-approved
//! document instantly stopped counting as approved and dropped out of the
//! activated fleet until an admin got round to the new file.
//!
//! The rule here instead: **a document is approved if it has ever been approved,
//! and stays approved until a newer version is approved in its place.** A
//! pending or rejected replacement is real information, but it is reported
//! alongside the status rather than by demoting it.
//!
//! Every read site calls [`derive`], which is what stops two callers from
//! disagreeing about the same document.

use crate::db::schemas::docs::{DocumentRejectReason, DocumentReviewStatus};

/// The fields of a document version that determine status. Deliberately not the
/// SeaORM model — both `driver_documents` and `driver_identity_documents` feed
/// this, and keeping it a plain struct is what makes the logic unit-testable
/// without a database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocVersion {
    pub id: i64,
    pub version: i32,
    pub status: DocumentReviewStatus,
    pub reason_code: Option<DocumentRejectReason>,
    pub reason_note: Option<String>,
}

/// The headline state of a document, as shown to the driver and as used to
/// decide whether a driver may go online.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DerivedDocStatus {
    /// No version has ever been submitted.
    NotSubmitted,
    /// Submitted, awaiting an admin decision, never previously approved.
    PendingReview,
    /// Most recent decision was a rejection, never previously approved.
    Rejected,
    /// An approved version exists. A newer submission may be in flight — see
    /// the [`Replacement`] returned alongside.
    Approved,
}

/// A submission newer than the approved version of record. Only ever present
/// when the status is [`DerivedDocStatus::Approved`]; it is what lets the UI say
/// "approved, replacement under review" instead of picking one or the other.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Replacement {
    Pending {
        version: i32,
    },
    Rejected {
        version: i32,
        reason_code: Option<DocumentRejectReason>,
        reason_note: Option<String>,
    },
}

/// The full derived view of one document.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DerivedDoc {
    pub status: DerivedDocStatus,
    /// The version that status refers to: the approved one when approved,
    /// otherwise the latest submission. `None` when nothing was submitted.
    pub version: Option<i32>,
    /// Row id backing `status`, for admins who need to act on it.
    pub doc_id: Option<i64>,
    /// Set only when `status` is `Rejected` — a rejected *replacement* reports
    /// its reason under `replacement` instead, so the two never collide.
    pub reason_code: Option<DocumentRejectReason>,
    pub reason_note: Option<String>,
    pub replacement: Option<Replacement>,
}

/// Reduce every version of a single document to one status.
///
/// `rows` must all belong to the same (driver, document type); order does not
/// matter. Follows the table in §7 of DOCUMENT_VERSIONING.md.
pub fn derive(rows: &[DocVersion]) -> DerivedDoc {
    let latest = rows.iter().max_by_key(|r| r.version);

    let Some(latest) = latest else {
        return DerivedDoc {
            status: DerivedDocStatus::NotSubmitted,
            version: None,
            doc_id: None,
            reason_code: None,
            reason_note: None,
            replacement: None,
        };
    };

    let approved = rows
        .iter()
        .filter(|r| r.status == DocumentReviewStatus::Approved)
        .max_by_key(|r| r.version);

    match approved {
        Some(approved) => {
            // An approval outranks anything submitted after it. The newer row,
            // if any, is surfaced as a replacement rather than as the status —
            // this is the whole point of the module.
            let replacement = if latest.version > approved.version {
                match latest.status {
                    DocumentReviewStatus::Pending => {
                        Some(Replacement::Pending {
                            version: latest.version,
                        })
                    }
                    DocumentReviewStatus::Rejected => {
                        Some(Replacement::Rejected {
                            version: latest.version,
                            reason_code: latest.reason_code,
                            reason_note: latest.reason_note.clone(),
                        })
                    }
                    // A newer approval would have been picked as `approved`.
                    DocumentReviewStatus::Approved => None,
                }
            } else {
                None
            };

            DerivedDoc {
                status: DerivedDocStatus::Approved,
                version: Some(approved.version),
                doc_id: Some(approved.id),
                reason_code: None,
                reason_note: None,
                replacement,
            }
        }
        None => {
            let status = match latest.status {
                DocumentReviewStatus::Pending => {
                    DerivedDocStatus::PendingReview
                }
                DocumentReviewStatus::Rejected => DerivedDocStatus::Rejected,
                // Unreachable: an approved row would have matched above.
                DocumentReviewStatus::Approved => DerivedDocStatus::Approved,
            };
            DerivedDoc {
                status,
                version: Some(latest.version),
                doc_id: Some(latest.id),
                reason_code: latest.reason_code,
                reason_note: latest.reason_note.clone(),
                replacement: None,
            }
        }
    }
}

/// Whether this document currently satisfies an activation requirement.
///
/// Only [`DerivedDocStatus::Approved`] does. A pending replacement does not
/// change the answer, which is exactly the V3 fix.
pub fn is_approved(rows: &[DocVersion]) -> bool {
    derive(rows).status == DerivedDocStatus::Approved
}

/// The derived status of a profile photo.
///
/// The photo has no version rows at all — the file and its review columns live
/// on `driver`, so [`derive`] has nothing to work with and this reads the two
/// columns directly. Shared so the documents list and the upload gate cannot
/// disagree about whether a photo counts as approved.
pub fn photo_status(
    has_photo: bool,
    review: DocumentReviewStatus,
) -> DerivedDocStatus {
    if !has_photo {
        return DerivedDocStatus::NotSubmitted;
    }
    match review {
        DocumentReviewStatus::Approved => DerivedDocStatus::Approved,
        DocumentReviewStatus::Rejected => DerivedDocStatus::Rejected,
        DocumentReviewStatus::Pending => DerivedDocStatus::PendingReview,
    }
}

/// Whether the driver may submit a new version of this document.
///
/// **An approved document is frozen.** The version an admin verified must not
/// be swappable afterwards, or the approval says nothing about what the account
/// is actually holding — the driver could pass review on a real document and
/// then quietly replace it with something else.
///
/// Expiry deliberately does **not** reopen it. A document keeps its approved
/// status after its expiry date passes, so a rule that unfroze expired
/// documents would leave every driver one lapsed licence away from swapping it
/// unobserved. The cost is that renewals are not self-service: a driver with a
/// new licence needs an admin to reopen the document, which is the same
/// decision as approving it in the first place.
///
/// **Only `Approved` is locked.** Refusing a `PendingReview` document would be
/// defensible on the same grounds, but onboarding posts each document once and
/// a client retrying after a network error posts it again — so that rule would
/// break a legitimate retry to solve a problem we do not have. The app declines
/// to stack uploads on a pending document as a courtesy; the server does not
/// enforce it.
pub fn can_resubmit(status: DerivedDocStatus, unlocked: bool) -> bool {
    status != DerivedDocStatus::Approved || unlocked
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(version: i32, status: DocumentReviewStatus) -> DocVersion {
        DocVersion {
            id: version as i64,
            version,
            status,
            reason_code: None,
            reason_note: None,
        }
    }

    fn rejected(version: i32, code: DocumentRejectReason) -> DocVersion {
        DocVersion {
            id: version as i64,
            version,
            status: DocumentReviewStatus::Rejected,
            reason_code: Some(code),
            reason_note: None,
        }
    }

    // The six rows of the §7 table, in order.

    #[test]
    fn no_versions_is_not_submitted() {
        let d = derive(&[]);
        assert_eq!(d.status, DerivedDocStatus::NotSubmitted);
        assert_eq!(d.version, None);
        assert!(d.replacement.is_none());
        assert!(!is_approved(&[]));
    }

    #[test]
    fn only_pending_is_pending_review() {
        let rows = [v(1, DocumentReviewStatus::Pending)];
        let d = derive(&rows);
        assert_eq!(d.status, DerivedDocStatus::PendingReview);
        assert_eq!(d.version, Some(1));
        assert!(!is_approved(&rows));
    }

    #[test]
    fn only_rejected_is_rejected_and_carries_its_reason() {
        let rows = [rejected(1, DocumentRejectReason::ImageUnreadable)];
        let d = derive(&rows);
        assert_eq!(d.status, DerivedDocStatus::Rejected);
        assert_eq!(d.reason_code, Some(DocumentRejectReason::ImageUnreadable));
        assert!(!is_approved(&rows));
    }

    #[test]
    fn approved_latest_is_approved_with_no_replacement() {
        let rows = [v(1, DocumentReviewStatus::Approved)];
        let d = derive(&rows);
        assert_eq!(d.status, DerivedDocStatus::Approved);
        assert_eq!(d.version, Some(1));
        assert!(d.replacement.is_none());
        assert!(is_approved(&rows));
    }

    /// V3, the case that used to de-activate a working driver.
    #[test]
    fn approved_with_newer_pending_stays_approved() {
        let rows = [
            v(1, DocumentReviewStatus::Approved),
            v(2, DocumentReviewStatus::Pending),
        ];
        let d = derive(&rows);
        assert_eq!(d.status, DerivedDocStatus::Approved);
        assert_eq!(d.version, Some(1), "status refers to the approved version");
        assert_eq!(d.replacement, Some(Replacement::Pending { version: 2 }));
        assert!(is_approved(&rows));
    }

    #[test]
    fn approved_with_newer_rejected_stays_approved() {
        let rows = [
            v(1, DocumentReviewStatus::Approved),
            rejected(2, DocumentRejectReason::ExpiredDocument),
        ];
        let d = derive(&rows);
        assert_eq!(d.status, DerivedDocStatus::Approved);
        assert!(is_approved(&rows));
        // The rejection is reported, but under `replacement` — it must not leak
        // into the top-level reason, or the UI would show an approved document
        // with a rejection reason attached to it.
        assert_eq!(d.reason_code, None);
        assert_eq!(
            d.replacement,
            Some(Replacement::Rejected {
                version: 2,
                reason_code: Some(DocumentRejectReason::ExpiredDocument),
                reason_note: None,
            })
        );
    }

    // Ordering and multi-version behaviour.

    #[test]
    fn input_order_does_not_matter() {
        let ascending = [
            v(1, DocumentReviewStatus::Approved),
            v(2, DocumentReviewStatus::Pending),
        ];
        let descending = [
            v(2, DocumentReviewStatus::Pending),
            v(1, DocumentReviewStatus::Approved),
        ];
        assert_eq!(derive(&ascending), derive(&descending));
    }

    #[test]
    fn newest_approval_wins_over_older_approval() {
        let rows = [
            v(1, DocumentReviewStatus::Approved),
            v(2, DocumentReviewStatus::Approved),
        ];
        let d = derive(&rows);
        assert_eq!(d.version, Some(2));
        assert_eq!(d.doc_id, Some(2));
        assert!(d.replacement.is_none());
    }

    #[test]
    fn reject_then_resubmit_reads_as_pending_not_rejected() {
        let rows = [
            rejected(1, DocumentRejectReason::PartialDocument),
            v(2, DocumentReviewStatus::Pending),
        ];
        let d = derive(&rows);
        assert_eq!(d.status, DerivedDocStatus::PendingReview);
        assert_eq!(d.version, Some(2));
        // The old rejection reason must not follow the driver onto the new
        // submission — §9 is explicit that a resubmitted row reads "under
        // review" and never keeps showing "rejected".
        assert_eq!(d.reason_code, None);
    }

    #[test]
    fn approval_of_a_replacement_moves_the_record_and_clears_it() {
        let rows = [
            v(1, DocumentReviewStatus::Approved),
            v(2, DocumentReviewStatus::Approved),
            v(3, DocumentReviewStatus::Pending),
        ];
        let d = derive(&rows);
        assert_eq!(d.status, DerivedDocStatus::Approved);
        assert_eq!(d.version, Some(2));
        assert_eq!(d.replacement, Some(Replacement::Pending { version: 3 }));
    }

    // Resubmission lock.

    /// The whole rule: an approved document offers the driver nothing to press.
    /// This is what stops a driver passing review on a real document and then
    /// quietly replacing it with something else.
    #[test]
    fn an_approved_document_is_frozen() {
        assert!(!can_resubmit(DerivedDocStatus::Approved, false));
    }

    /// Expiry is deliberately not consulted. A document keeps its approved
    /// status once it lapses, so unfreezing expired documents would leave every
    /// driver one expiry date away from swapping one unobserved — and it is the
    /// swap, not the lapse, that this guards against.
    #[test]
    fn expiry_does_not_reopen_an_approved_document() {
        // Same call, whatever the date: there is no date input any more, which
        // is the point. A renewal goes through an admin, exactly like the
        // original approval did.
        assert!(!can_resubmit(DerivedDocStatus::Approved, false));
    }

    #[test]
    fn an_admin_unlock_is_the_only_way_back() {
        assert!(can_resubmit(DerivedDocStatus::Approved, true));
    }

    /// Nothing but an approval freezes a document — a driver fixing a rejected
    /// upload, or replacing one nobody has looked at, is never blocked.
    #[test]
    fn only_an_approval_freezes_a_document() {
        for status in [
            DerivedDocStatus::NotSubmitted,
            DerivedDocStatus::PendingReview,
            DerivedDocStatus::Rejected,
        ] {
            assert!(can_resubmit(status, false), "{status:?} must stay open");
        }
    }

    #[test]
    fn requires_note_only_for_other() {
        assert!(DocumentRejectReason::Other.requires_note());
        for code in [
            DocumentRejectReason::ImageUnreadable,
            DocumentRejectReason::PartialDocument,
            DocumentRejectReason::WrongDocumentType,
            DocumentRejectReason::ExpiredDocument,
            DocumentRejectReason::NameMismatch,
        ] {
            assert!(
                !code.requires_note(),
                "{code:?} should not require a note"
            );
        }
    }
}
