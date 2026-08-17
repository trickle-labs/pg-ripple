//! NS-RL live monitoring stream tables — v0.110.0.
//!
//! Provides:
//! - `pg_ripple.enable_er_monitoring()` — idempotent: creates three stream tables
//! - `pg_ripple.disable_er_monitoring()` — drops the three stream tables if they exist

use pgrx::prelude::*;

#[pg_schema]
mod pg_ripple {
    use pgrx::prelude::*;

    // ── enable_er_monitoring() ────────────────────────────────────────────────

    /// Create the three ER live monitoring stream tables (idempotent).
    ///
    /// Created tables:
    /// - `_pg_ripple.er_unresolved_entities` — entities with no `owl:sameAs` link
    /// - `_pg_ripple.er_cluster_sizes`        — union-find cluster size statistics
    /// - `_pg_ripple.er_resolution_dashboard` — aggregate counts
    ///
    /// ```sql
    /// SELECT pg_ripple.enable_er_monitoring();
    /// ```
    #[pg_extern(schema = "pg_ripple")]
    pub fn enable_er_monitoring() {
        // ── er_unresolved_entities ────────────────────────────────────────────
        Spi::run(
            "CREATE TABLE IF NOT EXISTS _pg_ripple.er_unresolved_entities (
                entity_id    BIGINT      NOT NULL,
                entity_iri   TEXT,
                checked_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
                PRIMARY KEY (entity_id)
            )",
        )
        .unwrap_or_else(|e| {
            pgrx::warning!("enable_er_monitoring: could not create er_unresolved_entities: {e}")
        });

        Spi::run(
            "COMMENT ON TABLE _pg_ripple.er_unresolved_entities IS \
             'ER monitoring: entities with no owl:sameAs link (v0.110.0). \
              Refreshed every ~5 s by enable_er_monitoring().'",
        )
        .ok();

        // ── er_cluster_sizes ──────────────────────────────────────────────────
        Spi::run(
            "CREATE TABLE IF NOT EXISTS _pg_ripple.er_cluster_sizes (
                canon        BIGINT      NOT NULL,
                cluster_size BIGINT      NOT NULL,
                computed_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
                PRIMARY KEY (canon)
            )",
        )
        .unwrap_or_else(|e| {
            pgrx::warning!("enable_er_monitoring: could not create er_cluster_sizes: {e}")
        });

        Spi::run(
            "COMMENT ON TABLE _pg_ripple.er_cluster_sizes IS \
             'ER monitoring: union-find cluster size statistics (v0.110.0). \
              Refreshed every ~30 s by enable_er_monitoring().'",
        )
        .ok();

        // ── er_resolution_dashboard ───────────────────────────────────────────
        Spi::run(
            "CREATE TABLE IF NOT EXISTS _pg_ripple.er_resolution_dashboard (
                id                  BIGSERIAL   PRIMARY KEY,
                pending_candidates  BIGINT      NOT NULL DEFAULT 0,
                blocked_merges      BIGINT      NOT NULL DEFAULT 0,
                total_sameas_links  BIGINT      NOT NULL DEFAULT 0,
                entity_clusters     BIGINT      NOT NULL DEFAULT 0,
                largest_cluster     BIGINT      NOT NULL DEFAULT 0,
                computed_at         TIMESTAMPTZ NOT NULL DEFAULT now()
            )",
        )
        .unwrap_or_else(|e| {
            pgrx::warning!("enable_er_monitoring: could not create er_resolution_dashboard: {e}")
        });

        Spi::run(
            "COMMENT ON TABLE _pg_ripple.er_resolution_dashboard IS \
             'ER monitoring: aggregate resolution statistics (v0.110.0). \
              Refreshed every ~10 s by enable_er_monitoring().'",
        )
        .ok();

        // ── Seed er_resolution_dashboard with current counts ──────────────────
        let owl_sameas = "http://www.w3.org/2002/07/owl#sameAs";
        let total_links: i64 = Spi::get_one_with_args::<i64>(
            "SELECT COUNT(*)::bigint
             FROM _pg_ripple.vp_rare vr
             JOIN _pg_ripple.dictionary dp ON dp.id = vr.p
             WHERE dp.value = $1",
            &[pgrx::datum::DatumWithOid::from(owl_sameas)],
        )
        .unwrap_or(None)
        .unwrap_or(0);

        Spi::run_with_args(
            "INSERT INTO _pg_ripple.er_resolution_dashboard
                 (pending_candidates, blocked_merges, total_sameas_links,
                  entity_clusters, largest_cluster, computed_at)
             VALUES (0, 0, $1, 0, 0, now())",
            &[pgrx::datum::DatumWithOid::from(total_links)],
        )
        .unwrap_or_else(|e| pgrx::warning!("enable_er_monitoring: could not seed dashboard: {e}"));
    }

    // ── disable_er_monitoring() ───────────────────────────────────────────────

    /// Drop the three ER monitoring stream tables if they exist (idempotent).
    ///
    /// ```sql
    /// SELECT pg_ripple.disable_er_monitoring();
    /// ```
    #[pg_extern(schema = "pg_ripple")]
    pub fn disable_er_monitoring() {
        for table in &[
            "_pg_ripple.er_unresolved_entities",
            "_pg_ripple.er_cluster_sizes",
            "_pg_ripple.er_resolution_dashboard",
        ] {
            let sql = format!("DROP TABLE IF EXISTS {table}");
            Spi::run(&sql).unwrap_or_else(|e| {
                pgrx::warning!("disable_er_monitoring: could not drop {table}: {e}")
            });
        }
    }
}

/// Returns true if `_pg_ripple.<table>` exists.
///
/// A plain `DELETE FROM` against a nonexistent relation raises a real
/// PostgreSQL `ERROR`, which pgrx's SPI wrapper propagates as a Rust panic
/// rather than a `Result::Err` — so `.ok()` on the call never runs, it never
/// gets the chance to. Checking the catalog first (this query never errors,
/// even for a relation that doesn't exist) is the only way to actually skip
/// a missing table instead of merely intending to. Matches the existence
/// check already used in `bench.rs::run_pagerank_profile`.
fn er_table_exists(table: &str) -> bool {
    Spi::get_one_with_args::<bool>(
        "SELECT EXISTS(\
           SELECT 1 FROM pg_catalog.pg_class c \
           JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
           WHERE n.nspname = '_pg_ripple' AND c.relname = $1\
         )",
        &[pgrx::datum::DatumWithOid::from(table)],
    )
    .unwrap_or(None)
    .unwrap_or(false)
}

/// Prune ER monitoring tables older than `pg_ripple.er_monitoring_retention_days`.
///
/// Called by the merge background worker on each tick (worker 0 only).
/// Silently skips tables that don't exist yet (before `enable_er_monitoring()` is called).
/// (M16-01 v0.116.0)
pub fn er_monitoring_prune() {
    let days = crate::gucs::storage::ER_MONITORING_RETENTION_DAYS.get();
    let interval = format!("{days} days");

    // er_unresolved_entities uses checked_at
    if er_table_exists("er_unresolved_entities") {
        Spi::run_with_args(
            "DELETE FROM _pg_ripple.er_unresolved_entities \
             WHERE checked_at < now() - $1::interval",
            &[pgrx::datum::DatumWithOid::from(interval.as_str())],
        )
        .ok();
    }

    // er_cluster_sizes uses computed_at
    if er_table_exists("er_cluster_sizes") {
        Spi::run_with_args(
            "DELETE FROM _pg_ripple.er_cluster_sizes \
             WHERE computed_at < now() - $1::interval",
            &[pgrx::datum::DatumWithOid::from(interval.as_str())],
        )
        .ok();
    }

    // er_resolution_dashboard uses computed_at
    if er_table_exists("er_resolution_dashboard") {
        Spi::run_with_args(
            "DELETE FROM _pg_ripple.er_resolution_dashboard \
             WHERE computed_at < now() - $1::interval",
            &[pgrx::datum::DatumWithOid::from(interval.as_str())],
        )
        .ok();
    }
}
