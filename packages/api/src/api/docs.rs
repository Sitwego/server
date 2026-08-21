use std::{io::Read, str::FromStr, sync::Arc};

use axum::{
    Extension, Json,
    extract::{Path, Query},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use axum_typed_multipart::{FieldData, TryFromMultipart, TypedMultipart};
use nanoid::nanoid;
use redis_store::r_types::AppError;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use tempfile::NamedTempFile;

use tokio::time::Instant;
use tracing::info;
use utils::Result;

use crate::{
    APIContext,
    queries::{
        admin::docs::{AdminDocuments, DocKind},
        admin::drivers::AdminDrivers,
        docs::{Documents, DriverIdentityInputs},
        drivers::DriverQueries,
    },
    schemas::{docs::DriverDocumentType, vehicle::VehicleInfo},
    types::DriverId,
};

/// Header value used for cache control
pub static CACHE_CONTROL: &str = "public, max-age=604800, must-revalidate";

/// Request body for upload
#[derive(TryFromMultipart)]
pub struct UploadPayload {
    #[allow(dead_code)]
    #[form_data(limit = "unlimited")] // handled by axum
    file: FieldData<NamedTempFile>,
}

/// Successful upload response
#[derive(Serialize, Debug)]
pub struct UploadResponse {
    /// ID to attach uploaded file to object
    id: String,
    nonce: Vec<u8>,
    /// KMS ciphertext blob — the client must send this back when associating
    /// the file with a document record so it can be stored alongside the nonce.
    encrypted_key: Vec<u8>,
}

pub async fn handle_docs_upload(
    Extension(client_id): Extension<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
    TypedMultipart(UploadPayload { mut file }): TypedMultipart<UploadPayload>,
) -> Result<Json<UploadResponse>, AppError> {
    // Keep track of processing time
    let now = Instant::now();
    let bucket_id = &ctx.config.bucket;
    let key_id = &ctx.config.kms_key_id;
    //get file name or name it otherwise
    // let file_name = file.metadata.file_name.unwrap_or("un-named-file".to_string());

    // create a buffer to hold image data
    let mut buf = Vec::<u8>::new();

    //read file and write to buffer
    file.contents.read_to_end(&mut buf).map_err(|error| {
        AppError::InternalError(format!(
            "Failed to find nearest driver: {:?}",
            error
        ))
    })?;

    let original_file_size = buf.len();
    // create a file hash
    let file_hash = {
        let mut hasher = sha2::Sha256::new();
        hasher.update(&buf);
        hasher.finalize()
    };

    //TODO::
    let nid = nanoid!(10); // make file_id hash unique if uploading same image.

    // create a file id for storing in db
    let file_id = format!("driver-docs/{client_id}/{file_hash:02x}-{nid}");

    let id = format!("{file_hash:02x}-{nid}");

    let time_taken = Instant::now() - now;
    info!(
        "took {:?} time for processing file {:?}, length {:?}",
        time_taken, file_id, original_file_size
    );

    let now = Instant::now();
    let aws_instance = ctx.config.aws_credentials();
    // upload_file_to_s3 now returns both the nonce (ChaCha20 IV) and the
    // encrypted_key blob (KMS-encrypted data key). Both are sent to the client
    // and must be stored in the DB when the document record is saved.
    let (nonce, encrypted_key) = aws_instance
        .upload_file_to_s3(&buf, &file_id, bucket_id, key_id)
        .await?;
    let time_taken = Instant::now() - now;

    info!(
        "Time taken to upload to S3 bucket is {:?} Nonce {:?}",
        time_taken, nonce
    );

    Ok(Json(UploadResponse {
        id,
        nonce,
        encrypted_key,
    }))
}

#[derive(Debug, Deserialize)]
pub struct DriverIdentityDocuments {
    pub id_number: String,
    pub file_id_front: String,
    pub front_nonce: Vec<u8>,
    pub front_encrypted_key: Vec<u8>,
    pub back_nonce: Vec<u8>,
    pub back_encrypted_key: Vec<u8>,
    pub file_id_back: String,
}

/// Turn a document-write failure into a response.
///
/// A refusal — an approved document the driver may not replace — is a 409 with
/// a message they can act on. Everything else keeps the existing treatment:
/// `AppError::DatabaseError` logs the detail and tells the client only
/// "Database error", so a query fault cannot leak schema through the wire.
///
/// Without this the blanket `map_err` on each handler would flatten the refusal
/// into a 500, and the driver would be told the server was broken when in fact
/// they had been told no.
pub fn document_write_error(err: utils::Error) -> AppError {
    match err {
        utils::Error::Http(StatusCode::CONFLICT, message, _) => {
            AppError::Conflict(message)
        }
        other => AppError::DatabaseError(other.to_string()),
    }
}

// #[axum_macros::debug_handler]
pub async fn save_driver_identity_documents(
    Extension(client_id): Extension<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id_type): Path<String>,
    Json(body): Json<DriverIdentityDocuments>,
) -> Result<StatusCode, AppError> {
    ctx.db
        .save_driver_identity_documents(
            DriverId(client_id),
            DriverIdentityInputs {
                id_number: &body.id_number,
                document_subtype: &id_type,
                file_id_front: &body.file_id_front,
                front_nonce: &body.front_nonce,
                front_encrypted_key: &body.front_encrypted_key,
                back_nonce: &body.back_nonce,
                back_encrypted_key: &body.back_encrypted_key,
                file_id_back: &body.file_id_back,
            },
        )
        .await
        .map_err(document_write_error)?;
    Ok(StatusCode::OK)
}

#[derive(Debug, Deserialize)]
pub struct DriverDocuments {
    pub id: String,
    pub nonce: Vec<u8>,
    pub encrypted_key: Vec<u8>,
    pub expiry: String,
}

pub async fn save_driver_documents(
    Extension(client_id): Extension<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(doc_type): Path<String>,
    Json(body): Json<DriverDocuments>,
) -> Result<StatusCode, AppError> {
    let doc_type = DriverDocumentType::from_str(&doc_type)
        .ok()
        .ok_or(AppError::InternalError("Missing body doc_type".to_string()))?;
    ctx.db
        .save_driver_documents(
            DriverId(client_id),
            crate::queries::docs::DriverDocumentInput {
                file_id: &body.id,
                nonce: &body.nonce,
                encrypted_key: &body.encrypted_key,
                expiry: &body.expiry,
                doc_type,
            },
        )
        .await
        .map_err(document_write_error)?;
    Ok(StatusCode::OK)
}

pub async fn save_vehicle_info(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(client_id): Extension<String>,
    Json(body): Json<VehicleInfo>,
) -> Result<StatusCode, AppError> {
    ctx.db
        .save_vehicle_info(DriverId(client_id), body)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    Ok(StatusCode::OK)
}

/// Every document that applies to the authenticated driver, with its status and
/// — when refused — why.
///
/// The driver is taken from the auth extension, never from the request, so a
/// driver can only ever read their own documents.
pub async fn get_driver_documents(
    Extension(client_id): Extension<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Response, AppError> {
    let docs = ctx
        .db
        .driver_document_statuses(&client_id)
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?;
    Ok(Json(docs).into_response())
}

/// Serve one of the authenticated driver's own document images, decrypted.
///
/// `kind` is `document`, `identity` or `photo`, matching `kind` in
/// `GET /driver/documents`. Ownership is checked against the id in the token and
/// a mismatch is reported as 404 rather than 403, so this cannot be used to
/// probe which document ids exist (V8).
///
/// This replaces `get_driver_document`, which could never have worked: it passed
/// empty key material to the decrypt call instead of reading the row's nonce and
/// encrypted key.
pub async fn get_driver_document_image(
    Extension(client_id): Extension<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path((kind, doc_id)): Path<(String, i64)>,
    Query(q): Query<ImageSide>,
) -> Result<Response, AppError> {
    let back = q.side.as_deref() == Some("back");
    let bucket = &ctx.config.bucket;

    let (path_id, encrypted_key, nonce) = match kind
        .to_ascii_lowercase()
        .as_str()
    {
        "photo" => {
            let blob = ctx
                .db
                .get_driver_photo_ref(&client_id)
                .await
                .map_err(|e| AppError::InternalError(e.to_string()))?
                .ok_or_else(|| AppError::NotFound("no profile photo".into()))?;
            (
                format!("driver-docs/{client_id}/{}", blob.photo_id),
                blob.encrypted_key,
                blob.nonce,
            )
        }
        other => {
            let doc_kind = match other {
                "document" | "documents" => DocKind::Document,
                "identity" => DocKind::Identity,
                _ => {
                    return Err(AppError::ValidationError(format!(
                        "unknown document kind '{other}'"
                    )));
                }
            };
            let blob = ctx
                .db
                .get_document_blob_ref(doc_kind, doc_id, back)
                .await
                .map_err(|e| AppError::InternalError(e.to_string()))?
                .ok_or_else(|| {
                    AppError::NotFound("document not found".into())
                })?;

            // The id came from the path, so it has to be proved to belong to
            // the caller before anything is decrypted.
            if blob.driver_id != client_id {
                return Err(AppError::NotFound("document not found".into()));
            }
            (
                format!("driver-docs/{client_id}/{}", blob.file_id),
                blob.encrypted_key,
                blob.nonce,
            )
        }
    };

    let data = ctx
        .config
        .aws_credentials()
        .get_uploaded_file_from_s3(&path_id, bucket, &encrypted_key, &nonce)
        .await?;

    Ok((
        [
            (header::CONTENT_TYPE, "image/jpeg".to_string()),
            (header::CONTENT_DISPOSITION, "inline".to_owned()),
            // A document image is personal data; it must not sit in a shared
            // cache, and the app refetches it rarely enough not to need one.
            (header::CACHE_CONTROL, "private, no-store".to_owned()),
        ],
        data,
    )
        .into_response())
}

/// Which side of a two-sided document to serve.
#[derive(Debug, Deserialize)]
pub struct ImageSide {
    pub side: Option<String>,
}

/// Every version of one of the driver's documents, newest first.
pub async fn get_driver_document_history(
    Extension(client_id): Extension<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(doc_type): Path<String>,
) -> Result<Response, AppError> {
    let doc_type = DriverDocumentType::from_str(&doc_type).map_err(|_| {
        AppError::ValidationError(format!("unknown document type '{doc_type}'"))
    })?;
    let versions = ctx
        .db
        .driver_document_history(&client_id, doc_type)
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?;
    Ok(Json(versions).into_response())
}

pub async fn get_driver_document(
    Extension(client_id): Extension<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(path_id): Path<String>,
) -> Result<Response, AppError> {
    let bucket = &ctx.config.bucket;
    let path_id = format!("driver-docs/{client_id}/{path_id}");
    // TODO: look up (nonce, encrypted_key) from driver_documents by file_id
    // before this endpoint can work correctly.
    let aws_instance = ctx.config.aws_credentials();
    let res = aws_instance
        .get_uploaded_file_from_s3(&path_id, bucket, &[], &[])
        .await
        .map(|data: Vec<u8>| {
            (
                [
                    (header::CONTENT_TYPE, "image/jpeg".to_string()),
                    (header::CONTENT_DISPOSITION, "inline".to_owned()),
                    (header::CACHE_CONTROL, CACHE_CONTROL.to_owned()),
                ],
                data,
            )
                .into_response()
        })?;

    Ok(res)
}

pub async fn get_profile_photo(
    Extension(ctx): Extension<Arc<APIContext>>,
    Path((ulid, path_id)): Path<(String, String)>,
) -> Result<Response, AppError> {
    let bucket = &ctx.config.bucket;
    let path_id = format!("driver-docs/{ulid}/{path_id}");
    // Retrieve both the nonce and the encrypted_key blob stored at upload time.
    let (nonce, encrypted_key) = ctx.db.get_driver_photo_info(&ulid).await?;
    let aws_instance = ctx.config.aws_credentials();
    let res = aws_instance
        .get_uploaded_file_from_s3(&path_id, bucket, &encrypted_key, &nonce)
        .await
        .map(|data: Vec<u8>| {
            (
                [
                    (header::CONTENT_TYPE, "image/jpeg".to_string()),
                    (header::CONTENT_DISPOSITION, "attachment".to_owned()),
                    (header::CACHE_CONTROL, CACHE_CONTROL.to_owned()),
                ],
                data,
            )
                .into_response()
        })?;

    Ok(res)
}
