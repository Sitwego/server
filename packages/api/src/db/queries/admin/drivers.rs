//! Admin-plane queries for the driver directory (list / search).
//!
//! Reached only through the private admin listener. The `driver` row carries
//! status flags + the (encrypted) photo ref; the human-readable name lives on
//! the related `profile`, so we LEFT JOIN it. Contact data and the profile
//! photo are envelope-encrypted — decrypting them per row would mean a KMS call
//! per driver, so the list returns only cheap fields and the per-driver detail
//! view decrypts on demand.

use db_store::Database;
use sea_orm::{
    ActiveValue::Set, ColumnTrait, FromQueryResult, JoinType, Order,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, RelationTrait,
    entity::prelude::*, sea_query::NullOrdering,
};
use serde::Serialize;
use utils::Result;
use utils::collections::FxHashMap;
use utils::hashing_algo::{CryptoError, extract_contact_info};

use crate::schemas::docs::{DocumentReviewStatus, VehicleClass};
use crate::schemas::ride_request::{self, RideRequestStatus};
use crate::schemas::{driver, profile, vehicle, vehicle_category_mappings};
use crate::types::VehicleCategory;

/// One row of the admin driver directory.
#[derive(Debug, Serialize, FromQueryResult)]
pub struct DriverListView {
    pub id: String,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    /// S3 ref for the profile photo. The image itself is decrypted on demand by
    /// the detail view, never in the list.
    pub photo_id: Option<String>,
    pub activated: Option<bool>,
    pub has_onboarded: Option<bool>,
    pub created_at: DateTimeWithTimeZone,
}

/// Full row for the per-driver detail header. Carries the envelope-encrypted
/// contact blob so the handler can decrypt email/phone on demand (the same way
/// `captain::get_driver_simple_profile` does for the driver app).
#[derive(Debug, FromQueryResult)]
pub struct DriverDetailRow {
    pub id: String,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub photo_id: Option<String>,
    pub activated: Option<bool>,
    pub has_onboarded: Option<bool>,
    pub created_at: DateTimeWithTimeZone,
    pub contact_data: Option<Vec<u8>>,
    pub nonce: Option<Vec<u8>>,
    pub encrypted_key: Option<Vec<u8>>,
}

impl DriverDetailRow {
    /// The driver's decrypted email address. `None` when there is none, or when
    /// the account predates key storage and it cannot be recovered.
    pub async fn contact_email(&self) -> Result<Option<String>, CryptoError> {
        let (Some(data), Some(nonce), Some(key)) =
            (&self.contact_data, &self.nonce, &self.encrypted_key)
        else {
            return Ok(None);
        };
        if key.is_empty() {
            return Ok(None);
        }
        let (email, _phone) = extract_contact_info(data, nonce, key).await?;
        Ok(Some(email).filter(|e| !e.trim().is_empty()))
    }
}

/// Envelope-encryption material for a driver's profile photo. The S3 key is
/// `driver-docs/{driver_id}/{photo_id}`, mirroring `get_profile_photo`.
#[derive(Debug)]
pub struct DriverPhotoRef {
    pub photo_id: String,
    pub nonce: Vec<u8>,
    pub encrypted_key: Vec<u8>,
}

#[derive(Debug, FromQueryResult)]
struct LiveDriverRow {
    id: String,
    first_name: Option<String>,
    last_name: Option<String>,
    photo_id: Option<String>,
    photo_review_status: DocumentReviewStatus,
}

/// What the live map shows about a driver besides their position.
#[derive(Debug)]
pub struct LiveDriverDetail {
    pub id: String,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    /// Only an approved photo is ever shown.
    pub has_photo: bool,
    pub plate_number: Option<String>,
    pub vehicle_class: Option<VehicleClass>,
}

pub trait AdminDrivers {
    /// List drivers newest-first, joined to their profile for the display name.
    /// `limit`/`offset` page the result; name/ID filtering is done client-side
    /// in the admin UI over the returned page.
    fn list_drivers(
        &self,
        limit: u64,
        offset: u64,
    ) -> impl std::future::Future<Output = Result<Vec<DriverListView>>> + Send;

    /// How many drivers an admin has switched on — the fleet that can take
    /// work. Counted in the database: the directory above is paged, so summing
    /// a page would stop being the truth the moment the fleet outgrows one.
    fn activated_driver_count(
        &self,
    ) -> impl std::future::Future<Output = Result<u64>> + Send;

    /// Drivers holding a ride between acceptance and completion. Location
    /// pings on such a ride bypass the geo buckets and the driver is out of
    /// the dispatch pool, so presence has to find them here.
    fn on_trip_driver_ids(
        &self,
    ) -> impl std::future::Future<Output = Result<Vec<String>>> + Send;

    /// Name, photo state and vehicle for each of `driver_ids`, for the live
    /// map. Ids with no driver row are left out.
    fn live_driver_details(
        &self,
        driver_ids: &[String],
    ) -> impl std::future::Future<Output = Result<Vec<LiveDriverDetail>>> + Send;

    /// Fetch one driver joined to their profile, including the encrypted contact
    /// blob (decrypted by the handler) — backs the detail header.
    fn get_driver_detail(
        &self,
        driver_id: &str,
    ) -> impl std::future::Future<Output = Result<Option<DriverDetailRow>>> + Send;

    /// S3 key + envelope material for a driver's profile photo, so the admin
    /// plane can stream a decrypted copy. `None` if no photo was uploaded.
    fn get_driver_photo_ref(
        &self,
        driver_id: &str,
    ) -> impl std::future::Future<Output = Result<Option<DriverPhotoRef>>> + Send;

    /// Set the categories a driver's vehicle QUALIFIES for, after the admin has
    /// reviewed the vehicle info + documents. This is the eligibility set; the
    /// driver later chooses which of these to actively serve. Replaces the
    /// existing set, preserving the driver's `is_active` choice for any category
    /// that is retained; newly-added categories start active.
    fn set_driver_qualifying_categories(
        &self,
        driver_id: &str,
        vehicle_id: &str,
        categories: &[VehicleCategory],
    ) -> impl std::future::Future<Output = Result<()>> + Send;
}

impl AdminDrivers for Database {
    async fn list_drivers(
        &self,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<DriverListView>> {
        let rows = driver::Entity::find()
            .select_only()
            .column(driver::Column::Id)
            .column_as(profile::Column::FirstName, "first_name")
            .column_as(profile::Column::LastName, "last_name")
            .column(driver::Column::PhotoId)
            .column(driver::Column::Activated)
            .column(driver::Column::HasOnboarded)
            .column(driver::Column::CreatedAt)
            .join(JoinType::LeftJoin, driver::Relation::Profile.def())
            .order_by_desc(driver::Column::CreatedAt)
            .limit(limit)
            .offset(offset)
            .into_model::<DriverListView>()
            .all(self.conn())
            .await?;

        Ok(rows)
    }

    async fn activated_driver_count(&self) -> Result<u64> {
        // `activated` is nullable, so the filter is stated as `= TRUE` rather
        // than as a negation of "off": only an explicit yes counts, and a row
        // carrying no decision is not one.
        let count = driver::Entity::find()
            .filter(driver::Column::Activated.eq(true))
            .count(self.conn())
            .await?;

        Ok(count)
    }

    async fn on_trip_driver_ids(&self) -> Result<Vec<String>> {
        let ids = ride_request::Entity::find()
            .select_only()
            .column(ride_request::Column::DriverId)
            .distinct()
            .filter(
                ride_request::Column::RequestStatus
                    .is_in(RideRequestStatus::ON_TRIP),
            )
            .into_tuple::<String>()
            .all(self.conn())
            .await?;
        Ok(ids)
    }

    async fn live_driver_details(
        &self,
        driver_ids: &[String],
    ) -> Result<Vec<LiveDriverDetail>> {
        if driver_ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = driver::Entity::find()
            .select_only()
            .column(driver::Column::Id)
            .column_as(profile::Column::FirstName, "first_name")
            .column_as(profile::Column::LastName, "last_name")
            .column(driver::Column::PhotoId)
            .column(driver::Column::PhotoReviewStatus)
            .join(JoinType::LeftJoin, driver::Relation::Profile.def())
            .filter(driver::Column::Id.is_in(driver_ids.iter().cloned()))
            .into_model::<LiveDriverRow>()
            .all(self.conn())
            .await?;

        // A driver can have more than one vehicle row; the newest is the one
        // they are driving.
        let mut vehicles: FxHashMap<String, (String, String)> =
            FxHashMap::default();
        for v in vehicle::Entity::find()
            .filter(vehicle::Column::DriverId.is_in(driver_ids.iter().cloned()))
            .order_by_with_nulls(
                vehicle::Column::CreatedAt,
                Order::Desc,
                NullOrdering::Last,
            )
            .all(self.conn())
            .await?
        {
            vehicles
                .entry(v.driver_id)
                .or_insert((v.plate_number, v.vehicle_type));
        }

        Ok(rows
            .into_iter()
            .map(|row| {
                let vehicle = vehicles.remove(&row.id);
                LiveDriverDetail {
                    has_photo: row.photo_id.is_some()
                        && row.photo_review_status
                            == DocumentReviewStatus::Approved,
                    id: row.id,
                    first_name: row.first_name,
                    last_name: row.last_name,
                    plate_number: vehicle
                        .as_ref()
                        .map(|(plate, _)| plate.clone()),
                    vehicle_class: vehicle.map(|(_, kind)| {
                        VehicleClass::from_vehicle_type(&kind)
                    }),
                }
            })
            .collect())
    }

    async fn get_driver_detail(
        &self,
        driver_id: &str,
    ) -> Result<Option<DriverDetailRow>> {
        let row = driver::Entity::find_by_id(driver_id)
            .select_only()
            .column(driver::Column::Id)
            .column_as(profile::Column::FirstName, "first_name")
            .column_as(profile::Column::LastName, "last_name")
            .column(driver::Column::PhotoId)
            .column(driver::Column::Activated)
            .column(driver::Column::HasOnboarded)
            .column(driver::Column::CreatedAt)
            .column(profile::Column::ContactData)
            .column(profile::Column::Nonce)
            .column(profile::Column::EncryptedKey)
            .join(JoinType::LeftJoin, driver::Relation::Profile.def())
            .into_model::<DriverDetailRow>()
            .one(self.conn())
            .await?;

        Ok(row)
    }

    async fn get_driver_photo_ref(
        &self,
        driver_id: &str,
    ) -> Result<Option<DriverPhotoRef>> {
        let row =
            driver::Entity::find_by_id(driver_id).one(self.conn()).await?;

        Ok(row.and_then(|d| {
            match (d.photo_id, d.photo_nonce, d.photo_encrypted_key) {
                (Some(photo_id), Some(nonce), Some(encrypted_key)) => {
                    Some(DriverPhotoRef {
                        photo_id,
                        nonce,
                        encrypted_key,
                    })
                }
                _ => None,
            }
        }))
    }

    async fn set_driver_qualifying_categories(
        &self,
        driver_id: &str,
        vehicle_id: &str,
        categories: &[VehicleCategory],
    ) -> Result<()> {
        let driver_id = driver_id.to_string();
        let vehicle_id = vehicle_id.to_string();
        let categories = categories.to_vec();
        self.transaction(move |tx| {
            let driver_id = driver_id.clone();
            let vehicle_id = vehicle_id.clone();
            let categories = categories.clone();
            Box::pin(async move {
                // The vehicle must exist and belong to this driver — guards
                // against a stale/wrong vehicle_id before the FK constraint.
                let vehicle_exists = vehicle::Entity::find_by_id(&vehicle_id)
                    .filter(vehicle::Column::DriverId.eq(&driver_id))
                    .one(&*tx)
                    .await?
                    .is_some();
                if !vehicle_exists {
                    return Err(utils::Error::Http(
                        axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                        format!(
                            "Vehicle {} not found for this driver",
                            vehicle_id
                        ),
                        hyper::HeaderMap::new(),
                    ));
                }

                // Preserve the driver's active choice for categories that are
                // being retained; a freshly-assigned category starts active so
                // it is immediately serveable.
                let prior: std::collections::BTreeMap<VehicleCategory, bool> =
                    vehicle_category_mappings::Entity::find()
                        .filter(
                            vehicle_category_mappings::Column::DriverId
                                .eq(&driver_id),
                        )
                        .all(&*tx)
                        .await?
                        .into_iter()
                        .map(|m| (m.category, m.is_active))
                        .collect();

                vehicle_category_mappings::Entity::delete_many()
                    .filter(
                        vehicle_category_mappings::Column::DriverId
                            .eq(&driver_id),
                    )
                    .exec(&*tx)
                    .await?;

                if categories.is_empty() {
                    return Ok(());
                }

                let now = chrono::Utc::now().fixed_offset();
                let models: Vec<vehicle_category_mappings::ActiveModel> =
                    categories
                        .into_iter()
                        .map(|cat| {
                            let is_active =
                                prior.get(&cat).copied().unwrap_or(true);
                            vehicle_category_mappings::ActiveModel {
                                vehicle_id: Set(vehicle_id.clone()),
                                category: Set(cat),
                                driver_id: Set(driver_id.clone()),
                                is_active: Set(is_active),
                                created_at: Set(now),
                                updated_at: Set(now),
                            }
                        })
                        .collect();

                vehicle_category_mappings::Entity::insert_many(models)
                    .exec(&*tx)
                    .await?;
                Ok(())
            })
        })
        .await
    }
}
