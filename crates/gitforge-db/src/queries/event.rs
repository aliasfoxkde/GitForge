//! // Event Queries
//!
//! //_event query implementations.

//! [domain] query implementations.

use crate::connection::{acquire_timed, begin_immediate};
use crate::models::*;
use crate::Pool;
use gitforge_common::{Error, Result};
use sqlx::Row;
use chrono::{DateTime, Utc};
use uuid::Uuid;
use crate::queries::shared::*;

pub struct EventQueries;

impl EventQueries {
    /// Create a new event
    pub async fn create(pool: &Pool, event: &crate::models::Event) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO events (id, event_type, payload, created_at)
            VALUES (?, ?, ?, ?)
            "#,
        )
        .bind(event.id.to_string())
        .bind(&event.event_type)
        .bind(event.payload.to_string())
        .bind(event.created_at.to_rfc3339())
        .execute(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to create event: {e}")))?;
        Ok(())
    }

    /// List events by type
    pub async fn list_by_type(
        pool: &Pool,
        event_type: &str,
        limit: i64,
    ) -> Result<Vec<crate::models::Event>> {
        let rows = sqlx::query(
            "SELECT * FROM events WHERE event_type = ? ORDER BY created_at DESC LIMIT ?",
        )
        .bind(event_type)
        .bind(limit)
        .fetch_all(pool.pool())
        .await
        .map_err(|e| Error::database(format!("failed to list events: {e}")))?;

        let events = rows
            .into_iter()
            .map(hydrate_event)
            .collect::<Result<Vec<_>>>()?;

        Ok(events)
    }

    /// List recent events
    pub async fn list_recent(pool: &Pool, limit: i64) -> Result<Vec<crate::models::Event>> {
        let rows = sqlx::query("SELECT * FROM events ORDER BY created_at DESC LIMIT ?")
            .bind(limit)
            .fetch_all(pool.pool())
            .await
            .map_err(|e| Error::database(format!("failed to list events: {e}")))?;

        let events = rows
            .into_iter()
            .map(hydrate_event)
            .collect::<Result<Vec<_>>>()?;

        Ok(events)
    }
}
