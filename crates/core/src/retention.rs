//! Server-authoritative retention policy.
//!
//! Retention is a pure, deterministic selection over committed snapshots and
//! the current time. No mutable pin state is required:
//!
//! * Daily tier: keep every snapshot whose commit time is within the last
//!   `daily_days` days (a conservative superset of "one per day").
//! * Monthly pins: for each of the last `monthly_months` calendar months, pin
//!   the latest *complete* snapshot created in that month. The pinned snapshot
//!   is promoted from an already-created daily snapshot; no recapture happens.
//! * Yearly pins: for each of the last `yearly_years` calendar years, pin the
//!   latest complete snapshot created in that year.
//!
//! Snapshots whose timestamp cannot be parsed are always kept (conservative).
//! Removing a snapshot manifest is only a retention operation performed by the
//! server; blocks referenced only by removed snapshots are reclaimed later by
//! garbage collection.

use std::collections::HashSet;

use chrono::{DateTime, Datelike, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::manifest::{Manifest, SnapshotStatus};

fn default_daily_days() -> u32 {
    30
}

fn default_monthly_months() -> u32 {
    12
}

fn default_yearly_years() -> u32 {
    0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetentionPolicy {
    #[serde(default = "default_daily_days")]
    pub daily_days: u32,
    #[serde(default = "default_monthly_months")]
    pub monthly_months: u32,
    #[serde(default = "default_yearly_years")]
    pub yearly_years: u32,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            daily_days: default_daily_days(),
            monthly_months: default_monthly_months(),
            yearly_years: default_yearly_years(),
        }
    }
}

impl RetentionPolicy {
    pub fn validate(&self) -> crate::Result<()> {
        // Reasonable upper bounds to catch typos while allowing very long
        // retention. Zero disables a tier.
        if self.daily_days > 36_500 {
            return Err(crate::Error::Config(
                "retention.daily_days is unreasonably large".to_string(),
            ));
        }
        if self.monthly_months > 1_200 {
            return Err(crate::Error::Config(
                "retention.monthly_months is unreasonably large".to_string(),
            ));
        }
        if self.yearly_years > 200 {
            return Err(crate::Error::Config(
                "retention.yearly_years is unreasonably large".to_string(),
            ));
        }
        Ok(())
    }
}

struct Parsed<'a> {
    manifest: &'a Manifest,
    created: Option<DateTime<Utc>>,
}

fn parse_created(manifest: &Manifest) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&manifest.created_at)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// Return the IDs of snapshots that the policy no longer keeps. Snapshots not
/// listed must be retained.
pub fn snapshots_to_delete(
    snapshots: &[Manifest],
    policy: &RetentionPolicy,
    now: DateTime<Utc>,
) -> Vec<String> {
    let parsed: Vec<Parsed> = snapshots
        .iter()
        .map(|m| Parsed {
            manifest: m,
            created: parse_created(m),
        })
        .collect();

    let mut keep: HashSet<&str> = HashSet::new();

    // Daily tier (and conservatively keep unparseable timestamps and future
    // timestamps caused by clock skew).
    let cutoff = Utc
        .timestamp_opt(
            now.timestamp()
                .saturating_sub(i64::from(policy.daily_days) * 86_400),
            0,
        )
        .single();
    for p in &parsed {
        match p.created {
            None => {
                keep.insert(&p.manifest.snapshot_id);
            }
            Some(created) => {
                let dominated = match cutoff {
                    Some(c) => created >= c || created > now,
                    None => true,
                };
                if dominated {
                    keep.insert(&p.manifest.snapshot_id);
                }
            }
        }
    }

    // Monthly pins.
    if policy.monthly_months > 0 {
        let current_month = i64::from(now.year()) * 12 + i64::from(now.month0());
        for i in 0..i64::from(policy.monthly_months) {
            let target = current_month - i;
            let target_year = (target.div_euclid(12)) as i32;
            let target_month = (target.rem_euclid(12)) as u32 + 1;
            if let Some((id, _)) = latest_complete_in(&parsed, |created| {
                created.year() == target_year && created.month() == target_month
            }) {
                keep.insert(id);
            }
        }
    }

    // Yearly pins.
    if policy.yearly_years > 0 {
        let current_year = now.year();
        for i in 0..i32::try_from(policy.yearly_years).unwrap_or(i32::MAX) {
            let target_year = current_year - i;
            if let Some((id, _)) =
                latest_complete_in(&parsed, |created| created.year() == target_year)
            {
                keep.insert(id);
            }
        }
    }

    let mut delete: Vec<String> = snapshots
        .iter()
        .filter(|m| !keep.contains(m.snapshot_id.as_str()))
        .map(|m| m.snapshot_id.clone())
        .collect();
    delete.sort();
    delete
}

fn latest_complete_in<'a>(
    parsed: &'a [Parsed<'a>],
    predicate: impl Fn(DateTime<Utc>) -> bool,
) -> Option<(&'a str, DateTime<Utc>)> {
    parsed
        .iter()
        .filter_map(|p| {
            if p.manifest.status != SnapshotStatus::Complete {
                return None;
            }
            let created = p.created?;
            if predicate(created) {
                Some((p.manifest.snapshot_id.as_str(), created))
            } else {
                None
            }
        })
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{Entry, FORMAT_VERSION};

    fn snap(id: &str, created_at: &str, status: SnapshotStatus) -> Manifest {
        Manifest {
            format_version: FORMAT_VERSION,
            snapshot_id: id.to_string(),
            agent_id: "agent".to_string(),
            job: "job".to_string(),
            created_at: created_at.to_string(),
            status,
            entries: Vec::<Entry>::new(),
        }
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-03-15T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn default_policy_keeps_recent_daily_and_monthly_pins() {
        let snapshots = vec![
            snap("old", "2025-12-01T10:00:00Z", SnapshotStatus::Complete),
            snap("jan", "2026-01-10T10:00:00Z", SnapshotStatus::Complete),
            snap(
                "feb-early",
                "2026-02-01T10:00:00Z",
                SnapshotStatus::Complete,
            ),
            snap("feb-late", "2026-02-20T10:00:00Z", SnapshotStatus::Complete),
            snap("mar", "2026-03-10T10:00:00Z", SnapshotStatus::Complete),
        ];
        let policy = RetentionPolicy::default();
        let delete = snapshots_to_delete(&snapshots, &policy, now());
        // 2025-12 is outside the 12-month window? Window includes 2025-04..2026-03,
        // so December is inside; nothing in 2025 that is older than 12 months exists.
        assert_eq!(delete, vec!["feb-early".to_string()]);
    }

    #[test]
    fn daily_window_keeps_everything_recent() {
        let snapshots = vec![
            snap("a", "2026-03-14T10:00:00Z", SnapshotStatus::Partial),
            snap("b", "2026-03-10T10:00:00Z", SnapshotStatus::Complete),
        ];
        let policy = RetentionPolicy {
            daily_days: 30,
            monthly_months: 0,
            yearly_years: 0,
        };
        assert!(snapshots_to_delete(&snapshots, &policy, now()).is_empty());
    }

    #[test]
    fn monthly_pin_prefers_complete_snapshot() {
        let snapshots = vec![
            snap("complete", "2026-02-10T10:00:00Z", SnapshotStatus::Complete),
            snap(
                "partial-latest",
                "2026-02-28T10:00:00Z",
                SnapshotStatus::Partial,
            ),
        ];
        // Two months (current March + February) so February's pin is selected.
        let policy = RetentionPolicy {
            daily_days: 0,
            monthly_months: 2,
            yearly_years: 0,
        };
        let delete = snapshots_to_delete(&snapshots, &policy, now());
        assert_eq!(delete, vec!["partial-latest".to_string()]);
    }

    #[test]
    fn zero_policy_deletes_all_parseable_snapshots() {
        let snapshots = vec![snap("a", "2026-03-14T10:00:00Z", SnapshotStatus::Complete)];
        let policy = RetentionPolicy {
            daily_days: 0,
            monthly_months: 0,
            yearly_years: 0,
        };
        let delete = snapshots_to_delete(&snapshots, &policy, now());
        assert_eq!(delete, vec!["a".to_string()]);
    }

    #[test]
    fn yearly_pin_survives() {
        let snapshots = vec![
            snap("y2025", "2025-06-01T10:00:00Z", SnapshotStatus::Complete),
            snap(
                "y2025-late",
                "2025-11-01T10:00:00Z",
                SnapshotStatus::Partial,
            ),
            snap("y2026", "2026-01-01T10:00:00Z", SnapshotStatus::Complete),
        ];
        let policy = RetentionPolicy {
            daily_days: 0,
            monthly_months: 0,
            yearly_years: 2,
        };
        let delete = snapshots_to_delete(&snapshots, &policy, now());
        assert_eq!(delete, vec!["y2025-late".to_string()]);
    }

    #[test]
    fn future_and_unparseable_timestamps_are_kept() {
        let mut future = snap("future", "2030-01-01T00:00:00Z", SnapshotStatus::Complete);
        future.created_at = "2030-01-01T00:00:00Z".to_string();
        let mut bad = snap("bad", "2026-01-01T00:00:00Z", SnapshotStatus::Complete);
        bad.created_at = "not a date".to_string();
        let policy = RetentionPolicy {
            daily_days: 1,
            monthly_months: 0,
            yearly_years: 0,
        };
        let delete = snapshots_to_delete(&[future, bad], &policy, now());
        assert!(delete.is_empty());
    }
}
