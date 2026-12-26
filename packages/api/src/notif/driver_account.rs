//! What a driver is told about their account: it was activated, or one of
//! their documents was rejected.
//!
//! `category` is what the driver app routes a tap on. `system` opens the map,
//! its home screen, in every build; a build that knows
//! `DRIVER_DOCUMENT_REJECTED` can open the document instead. `OPEN_APP` is a
//! `click_action` its Android manifest already lists. FCM data values must all
//! be strings.

use std::str::FromStr;

use notif_api::NotificationBuilder;
use serde_json::{Value, json};

use crate::queries::docs::identity_label;
use crate::queries::driver_notifications::{
    DRIVER_ACTIVATED, DRIVER_DOCUMENT_REJECTED, RejectedDocument,
};
use crate::queries::resubmission::{KIND_IDENTITY, KIND_PHOTO};
use crate::schemas::docs::{DocumentRejectReason, DriverDocumentType};

const CHANNEL: &str = "system";
const CATEGORY: &str = "system";
const CLICK_ACTION: &str = "OPEN_APP";
const COLOR: &str = "#ed1380";

/// How much of an admin's reason the push shows. The email has all of it.
const PUSH_REASON_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq)]
pub struct AccountPush {
    pub title: &'static str,
    pub message: String,
    pub data: Value,
    /// A repeat with the same tag replaces the notification on the device.
    pub tag: String,
}

impl AccountPush {
    pub fn configure(
        self,
        builder: NotificationBuilder,
    ) -> NotificationBuilder {
        builder
            .title(self.title)
            .message(self.message)
            .data(self.data)
            .android_channel(CHANNEL)
            .android_color(COLOR)
            .android_tag(self.tag)
            .click_action(CLICK_ACTION)
            .high_priority()
    }
}

pub fn activated(driver_id: &str) -> AccountPush {
    AccountPush {
        title: "Your account is active! 🎉",
        message: "Welcome to SitWeGo! Your account has been approved. Go \
                  online and start accepting ride requests."
            .to_string(),
        data: json!({
            "category": CATEGORY,
            "type": DRIVER_ACTIVATED,
            "driver_id": driver_id,
            "action": "OPEN_HOME",
        }),
        tag: "driver-activated".to_string(),
    }
}

pub fn document_rejected(
    driver_id: &str,
    document: &RejectedDocument,
) -> AccountPush {
    let mut data = json!({
        "category": CATEGORY,
        "type": DRIVER_DOCUMENT_REJECTED,
        "driver_id": driver_id,
        "document_kind": document.document_kind,
        "document_type": document.document_type,
        "action": "OPEN_DOCUMENT",
    });
    if let Some(id) = document.document_id {
        data["document_id"] = json!(id.to_string());
    }
    AccountPush {
        title: "Document requires attention",
        message: format!(
            "Your {} was rejected. {} Please upload a corrected document.",
            document_name(document),
            sentence(&shorten(&reason_text(document), PUSH_REASON_CHARS)),
        ),
        data,
        tag: format!(
            "document-rejected-{}-{}",
            document.document_kind, document.document_type
        ),
    }
}

/// The document's name as it reads in the middle of a sentence.
pub fn document_name(document: &RejectedDocument) -> String {
    match document.document_kind.as_str() {
        KIND_PHOTO => "profile photo".to_string(),
        KIND_IDENTITY => {
            let label = one_line(&identity_label(&document.document_type));
            uncapitalise(&label)
        }
        _ => match DriverDocumentType::from_str(&document.document_type) {
            Ok(DriverDocumentType::DrivingLicense) => "driving licence",
            Ok(DriverDocumentType::PsvBadge) => "PSV badge",
            Ok(DriverDocumentType::PsvInsurance) => "insurance certificate",
            Ok(DriverDocumentType::CertificateOfGoodConduct) => {
                "certificate of good conduct"
            }
            Ok(DriverDocumentType::VehicleInspectionSticker) => {
                "vehicle inspection sticker"
            }
            Ok(DriverDocumentType::Kra) => "KRA PIN certificate",
            Ok(DriverDocumentType::None) | Err(_) => "document",
        }
        .to_string(),
    }
}

/// The admin's note when there is one, as the driver app shows it, otherwise
/// what the reason code means.
pub fn reason_text(document: &RejectedDocument) -> String {
    let note = document.reason_note.as_deref().map(one_line);
    if let Some(note) = note.filter(|n| !n.is_empty()) {
        return note;
    }
    match document.reason_code {
        Some(DocumentRejectReason::ImageUnreadable) => {
            "The image is blurry or unreadable."
        }
        Some(DocumentRejectReason::PartialDocument) => {
            "Part of the document is missing or cut off."
        }
        Some(DocumentRejectReason::WrongDocumentType) => {
            "This is not the document we asked for."
        }
        Some(DocumentRejectReason::ExpiredDocument) => {
            "The document has expired."
        }
        Some(DocumentRejectReason::NameMismatch) => {
            "The name does not match your profile."
        }
        Some(DocumentRejectReason::Other) | None => {
            "The document could not be accepted."
        }
    }
    .to_string()
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max - 1).collect();
    format!("{}…", cut.trim_end())
}

fn sentence(text: &str) -> String {
    if text.ends_with(['.', '!', '?', '…']) {
        text.to_string()
    } else {
        format!("{text}.")
    }
}

/// `National ID` to `national ID`, leaving a leading acronym alone.
fn uncapitalise(label: &str) -> String {
    let mut chars = label.chars();
    match (chars.next(), chars.next()) {
        (Some(first), Some(second)) if second.is_lowercase() => {
            format!("{}{}", first.to_lowercase(), &label[first.len_utf8()..])
        }
        _ => label.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rejected(
        kind: &str,
        document_type: &str,
        code: DocumentRejectReason,
        note: Option<&str>,
    ) -> RejectedDocument {
        RejectedDocument {
            document_kind: kind.into(),
            document_id: Some(42),
            document_type: document_type.into(),
            reason_code: Some(code),
            reason_note: note.map(str::to_owned),
        }
    }

    #[test]
    fn a_rejection_names_the_document_and_the_admins_reason() {
        let doc = rejected(
            "DOCUMENT",
            "DrivingLicense",
            DocumentRejectReason::Other,
            Some(" The image\nis blurry "),
        );
        let push = document_rejected("d1", &doc);
        assert_eq!(push.title, "Document requires attention");
        assert_eq!(
            push.message,
            "Your driving licence was rejected. The image is blurry. \
             Please upload a corrected document."
        );
        assert_eq!(
            push.data,
            json!({
                "category": "system",
                "type": "DRIVER_DOCUMENT_REJECTED",
                "driver_id": "d1",
                "document_id": "42",
                "document_kind": "DOCUMENT",
                "document_type": "DrivingLicense",
                "action": "OPEN_DOCUMENT",
            })
        );
    }

    #[test]
    fn a_reason_code_alone_reads_as_a_sentence() {
        let doc = rejected(
            "IDENTITY",
            "national_id",
            DocumentRejectReason::ExpiredDocument,
            None,
        );
        assert_eq!(
            document_rejected("d1", &doc).message,
            "Your national ID was rejected. The document has expired. \
             Please upload a corrected document."
        );
    }

    #[test]
    fn every_typed_document_has_a_readable_name() {
        use sea_orm::Iterable;
        for ty in DriverDocumentType::iter() {
            let raw = ty.to_string();
            let doc = rejected(
                "DOCUMENT",
                &raw,
                DocumentRejectReason::ImageUnreadable,
                None,
            );
            let name = document_name(&doc);
            assert_ne!(name, raw);
            assert!(!name.contains('_'), "{name}");
            if ty != DriverDocumentType::None {
                assert_ne!(name, "document", "{raw} has no name");
            }
        }
    }

    #[test]
    fn a_photo_rejection_has_no_document_id() {
        let mut doc = rejected(
            "PHOTO",
            "ProfilePhoto",
            DocumentRejectReason::ImageUnreadable,
            None,
        );
        doc.document_id = None;
        let push = document_rejected("d1", &doc);
        assert!(push.message.starts_with("Your profile photo was rejected."));
        assert!(push.data.get("document_id").is_none());
    }

    #[test]
    fn a_long_reason_is_cut_in_the_push_only() {
        let long = "é".repeat(500);
        let doc = rejected(
            "DOCUMENT",
            "Kra",
            DocumentRejectReason::Other,
            Some(&long),
        );
        assert!(document_rejected("d1", &doc).message.chars().count() < 300);
        assert_eq!(reason_text(&doc), long);
    }

    #[test]
    fn push_data_values_are_all_strings() {
        let doc = rejected(
            "DOCUMENT",
            "PsvBadge",
            DocumentRejectReason::NameMismatch,
            None,
        );
        for push in [activated("d1"), document_rejected("d1", &doc)] {
            let data = push.data.as_object().unwrap().clone();
            assert!(data.values().all(Value::is_string), "{data:?}");
        }
    }
}
