//! Per-asset 24h new-holders computation and classification for asset ranking cards (issue #36).
//!
//! Reuses the existing `trustline_snapshots` table (`migrations/010_create_trustlines.sql`)
//! rather than introducing parallel snapshot infrastructure. Uses multiple snapshot points
//! across the 24h window when available to distinguish sustained holder growth from
//! transient spikes where accounts briefly held an asset and then exited.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};

/// A single chronological holder-count observation for an asset.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct HolderSnapshotPoint {
    pub timestamp: DateTime<Utc>,
    pub holder_count: i64,
}

/// Classification of an asset's 24h holder movement for Top Movers ranking cards.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NewHoldersClassification {
    /// Net positive holder growth over 24h that is sustained through the end of the window.
    SustainedGrowth,
    /// Intermediate surge that largely reversed (holders briefly held then left).
    TransientChurn,
    /// Net zero change with no significant intermediate churn.
    Stable,
    /// Net negative change over the 24h window.
    Declining,
    /// Fewer than two snapshots in the 24h window (e.g. newly listed asset).
    InsufficientData,
}

/// 24h new-holders summary and classification for a single asset.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AssetNewHoldersSummary {
    pub asset_code: String,
    pub asset_issuer: String,
    pub current_holders: i64,
    /// `None` when fewer than two snapshots exist in the 24h window.
    pub baseline_holders_24h: Option<i64>,
    /// `current_holders - baseline_holders_24h`, or `None` when baseline is missing.
    pub net_new_holders_24h: Option<i64>,
    pub classification: NewHoldersClassification,
    pub snapshot_count: usize,
    /// Fraction of consecutive snapshot intervals with non-negative holder delta (`[0.0, 1.0]`).
    pub sustained_ratio: Option<f64>,
}

/// Classifies 24h holder movement from a slice of snapshot points.
///
/// Points are sorted chronologically internally so callers do not need to pre-sort.
#[must_use]
pub fn classify_new_holders(
    asset_code: &str,
    asset_issuer: &str,
    snapshots: &[HolderSnapshotPoint],
) -> AssetNewHoldersSummary {
    if snapshots.is_empty() {
        return AssetNewHoldersSummary {
            asset_code: asset_code.to_string(),
            asset_issuer: asset_issuer.to_string(),
            current_holders: 0,
            baseline_holders_24h: None,
            net_new_holders_24h: None,
            classification: NewHoldersClassification::InsufficientData,
            snapshot_count: 0,
            sustained_ratio: None,
        };
    }

    let mut ordered: Vec<HolderSnapshotPoint> = snapshots.to_vec();
    ordered.sort_by_key(|p| p.timestamp);

    let snapshot_count = ordered.len();
    let current_holders = ordered[snapshot_count - 1].holder_count;

    if snapshot_count < 2 {
        return AssetNewHoldersSummary {
            asset_code: asset_code.to_string(),
            asset_issuer: asset_issuer.to_string(),
            current_holders,
            baseline_holders_24h: None,
            net_new_holders_24h: None,
            classification: NewHoldersClassification::InsufficientData,
            snapshot_count,
            sustained_ratio: None,
        };
    }

    let baseline = ordered[0].holder_count;
    let net_new = current_holders - baseline;

    let mut peak = baseline;
    let mut non_negative_steps = 0usize;
    for pair in ordered.windows(2) {
        if pair[1].holder_count >= pair[0].holder_count {
            non_negative_steps += 1;
        }
        if pair[1].holder_count > peak {
            peak = pair[1].holder_count;
        }
    }

    let sustained_ratio = Some(non_negative_steps as f64 / (snapshot_count - 1) as f64);
    let peak_gain = peak - baseline;
    let reversal_from_peak = peak - current_holders;

    let classification = if net_new < 0 {
        NewHoldersClassification::Declining
    } else if net_new == 0 {
        if peak_gain > 0 {
            NewHoldersClassification::TransientChurn
        } else {
            NewHoldersClassification::Stable
        }
    } else if snapshot_count >= 3 && reversal_from_peak > net_new {
        // More than half of the peak 24h gain was lost before the end of the window.
        NewHoldersClassification::TransientChurn
    } else {
        NewHoldersClassification::SustainedGrowth
    };

    AssetNewHoldersSummary {
        asset_code: asset_code.to_string(),
        asset_issuer: asset_issuer.to_string(),
        current_holders,
        baseline_holders_24h: Some(baseline),
        net_new_holders_24h: Some(net_new),
        classification,
        snapshot_count,
        sustained_ratio,
    }
}

#[derive(Debug, FromRow)]
struct SnapshotRow {
    asset_code: String,
    asset_issuer: String,
    authorized_trustlines: i64,
    snapshot_at: DateTime<Utc>,
}

/// Computes the 24h new-holders summary for a single asset from `trustline_snapshots`.
pub async fn compute_asset_new_holders_24h(
    pool: &SqlitePool,
    asset_code: &str,
    asset_issuer: &str,
    now: DateTime<Utc>,
) -> Result<AssetNewHoldersSummary, sqlx::Error> {
    let window_start = now - Duration::hours(24);
    let rows = sqlx::query_as::<_, SnapshotRow>(
        r"
        SELECT asset_code, asset_issuer, authorized_trustlines, snapshot_at
        FROM trustline_snapshots
        WHERE asset_code = ?1
          AND asset_issuer = ?2
          AND snapshot_at >= ?3
          AND snapshot_at <= ?4
        ORDER BY snapshot_at ASC
        ",
    )
    .bind(asset_code)
    .bind(asset_issuer)
    .bind(window_start)
    .bind(now)
    .fetch_all(pool)
    .await?;

    let points: Vec<HolderSnapshotPoint> = rows
        .into_iter()
        .map(|r| HolderSnapshotPoint {
            timestamp: r.snapshot_at,
            holder_count: r.authorized_trustlines,
        })
        .collect();

    Ok(classify_new_holders(asset_code, asset_issuer, &points))
}

/// Computes 24h new-holders summaries for all assets with snapshots in `[now - 24h, now]`.
pub async fn compute_all_assets_new_holders_24h(
    pool: &SqlitePool,
    now: DateTime<Utc>,
) -> Result<Vec<AssetNewHoldersSummary>, sqlx::Error> {
    let window_start = now - Duration::hours(24);
    let rows = sqlx::query_as::<_, SnapshotRow>(
        r"
        SELECT asset_code, asset_issuer, authorized_trustlines, snapshot_at
        FROM trustline_snapshots
        WHERE snapshot_at >= ?1
          AND snapshot_at <= ?2
        ORDER BY asset_code ASC, asset_issuer ASC, snapshot_at ASC
        ",
    )
    .bind(window_start)
    .bind(now)
    .fetch_all(pool)
    .await?;

    let mut grouped: BTreeMap<(String, String), Vec<HolderSnapshotPoint>> = BTreeMap::new();
    for row in rows {
        grouped
            .entry((row.asset_code, row.asset_issuer))
            .or_default()
            .push(HolderSnapshotPoint {
                timestamp: row.snapshot_at,
                holder_count: row.authorized_trustlines,
            });
    }

    Ok(grouped
        .into_iter()
        .map(|((code, issuer), points)| classify_new_holders(&code, &issuer, &points))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(hours_ago: i64, now: DateTime<Utc>, holder_count: i64) -> HolderSnapshotPoint {
        HolderSnapshotPoint {
            timestamp: now - Duration::hours(hours_ago),
            holder_count,
        }
    }

    #[test]
    fn sustained_growth_classified_correctly() {
        let now = Utc::now();
        let points = vec![
            pt(24, now, 100),
            pt(16, now, 108),
            pt(8, now, 115),
            pt(0, now, 120),
        ];
        let summary = classify_new_holders("USDC", "GISSUER", &points);
        assert_eq!(summary.current_holders, 120);
        assert_eq!(summary.baseline_holders_24h, Some(100));
        assert_eq!(summary.net_new_holders_24h, Some(20));
        assert_eq!(
            summary.classification,
            NewHoldersClassification::SustainedGrowth
        );
        assert_eq!(summary.sustained_ratio, Some(1.0));
    }

    #[test]
    fn transient_spike_then_churn_detected() {
        let now = Utc::now();
        let points = vec![pt(24, now, 100), pt(12, now, 200), pt(0, now, 105)];
        let summary = classify_new_holders("USDC", "GISSUER", &points);
        assert_eq!(summary.net_new_holders_24h, Some(5));
        assert_eq!(
            summary.classification,
            NewHoldersClassification::TransientChurn
        );
    }

    #[test]
    fn zero_net_with_intermediate_spike_is_transient_churn() {
        let now = Utc::now();
        let points = vec![pt(24, now, 100), pt(12, now, 150), pt(0, now, 100)];
        let summary = classify_new_holders("USDC", "GISSUER", &points);
        assert_eq!(summary.net_new_holders_24h, Some(0));
        assert_eq!(
            summary.classification,
            NewHoldersClassification::TransientChurn
        );
    }

    #[test]
    fn flat_series_is_stable() {
        let now = Utc::now();
        let points = vec![pt(24, now, 100), pt(12, now, 100), pt(0, now, 100)];
        let summary = classify_new_holders("USDC", "GISSUER", &points);
        assert_eq!(summary.net_new_holders_24h, Some(0));
        assert_eq!(summary.classification, NewHoldersClassification::Stable);
    }

    #[test]
    fn net_outflow_is_declining() {
        let now = Utc::now();
        let points = vec![pt(24, now, 100), pt(0, now, 90)];
        let summary = classify_new_holders("USDC", "GISSUER", &points);
        assert_eq!(summary.net_new_holders_24h, Some(-10));
        assert_eq!(summary.classification, NewHoldersClassification::Declining);
    }

    #[test]
    fn single_or_empty_snapshots_return_insufficient_data() {
        let now = Utc::now();
        let empty = classify_new_holders("USDC", "GISSUER", &[]);
        assert_eq!(
            empty.classification,
            NewHoldersClassification::InsufficientData
        );
        assert_eq!(empty.net_new_holders_24h, None);

        let single = classify_new_holders("USDC", "GISSUER", &[pt(0, now, 42)]);
        assert_eq!(single.current_holders, 42);
        assert_eq!(
            single.classification,
            NewHoldersClassification::InsufficientData
        );
        assert_eq!(single.net_new_holders_24h, None);
    }

    #[test]
    fn unsorted_input_points_are_ordered_chronologically() {
        let now = Utc::now();
        let points = vec![pt(0, now, 130), pt(24, now, 100), pt(12, now, 115)];
        let summary = classify_new_holders("USDC", "GISSUER", &points);
        assert_eq!(summary.baseline_holders_24h, Some(100));
        assert_eq!(summary.current_holders, 130);
        assert_eq!(summary.net_new_holders_24h, Some(30));
        assert_eq!(
            summary.classification,
            NewHoldersClassification::SustainedGrowth
        );
    }

    async fn setup_db() -> SqlitePool {
        let pool = SqlitePool::connect(":memory:").await.unwrap();
        sqlx::query(
            r"
            CREATE TABLE trustline_snapshots (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                asset_code TEXT NOT NULL,
                asset_issuer TEXT NOT NULL,
                total_trustlines INTEGER NOT NULL,
                authorized_trustlines INTEGER NOT NULL,
                unauthorized_trustlines INTEGER NOT NULL,
                total_supply REAL NOT NULL,
                snapshot_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
            )
            ",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    #[tokio::test]
    async fn db_queries_compute_24h_new_holders_and_batch_rankings() {
        let pool = setup_db().await;
        let now = Utc::now();

        let inserts = [
            ("USDC", "G1", 100_i64, now - Duration::hours(24)),
            ("USDC", "G1", 112_i64, now - Duration::hours(12)),
            ("USDC", "G1", 125_i64, now),
            ("AQUA", "G2", 500_i64, now - Duration::hours(24)),
            ("AQUA", "G2", 650_i64, now - Duration::hours(12)),
            ("AQUA", "G2", 510_i64, now),
            // Outside 24h window — must be ignored
            ("USDC", "G1", 10_i64, now - Duration::hours(30)),
        ];

        for (code, issuer, auth, ts) in inserts {
            sqlx::query(
                "INSERT INTO trustline_snapshots
                 (asset_code, asset_issuer, total_trustlines, authorized_trustlines, unauthorized_trustlines, total_supply, snapshot_at)
                 VALUES (?1, ?2, ?3, ?4, 0, 1000.0, ?5)",
            )
            .bind(code)
            .bind(issuer)
            .bind(auth)
            .bind(auth)
            .bind(ts)
            .execute(&pool)
            .await
            .unwrap();
        }

        let usdc = compute_asset_new_holders_24h(&pool, "USDC", "G1", now)
            .await
            .unwrap();
        assert_eq!(usdc.net_new_holders_24h, Some(25));
        assert_eq!(
            usdc.classification,
            NewHoldersClassification::SustainedGrowth
        );

        let all = compute_all_assets_new_holders_24h(&pool, now)
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].asset_code, "AQUA");
        assert_eq!(
            all[0].classification,
            NewHoldersClassification::TransientChurn
        );
        assert_eq!(all[1].asset_code, "USDC");
        assert_eq!(all[1].net_new_holders_24h, Some(25));
    }
}
