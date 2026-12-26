//! V17 independent timing experiment. One row per completed event, with a
//! separate assignment from train/dev/test. Never substitute pair-vote time.
use super::{Draws, EPS, MIN_EVENTS, REPLICATES, bounds};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arm {
    Manual,
    Local,
    Hybrid,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    pub event_id: String,
    pub stratum: String,
    pub arm: Arm,
    pub photos: usize,
    pub operations: usize,
    pub wrong_decisions: usize,
    pub active_ms: u64,
    pub wall_ms: u64,
    pub preview_wait_ms: u64,
    pub network_wait_ms: u64,
    pub interrupted_ms: u64,
    pub preview_ms: Vec<u64>,
    pub requests: usize,
    pub estimated_micros: u64,
    pub peak_ram_bytes: u64,
    pub peak_vram_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub events: usize,
    pub missing_events: usize,
    pub photos: usize,
    pub wrong_decisions: usize,
    pub median_active_ms_per_100: Option<f64>,
    pub median_operations_per_100: Option<f64>,
    pub median_wall_ms_per_100: Option<f64>,
    pub wall_ms: u64,
    pub active_ms: u64,
    pub preview_wait_ms: u64,
    pub network_wait_ms: u64,
    pub interrupted_ms: u64,
    pub preview_p95_ms: Option<u64>,
    pub requests: usize,
    pub estimated_micros: u64,
    pub peak_ram_bytes: u64,
    pub peak_vram_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Study {
    pub manual: Summary,
    pub local: Summary,
    pub hybrid: Summary,
    pub matched_strata: bool,
    /// 1 - hybrid median / manual median.
    pub saving: Option<f64>,
    pub lower: Option<f64>,
    pub upper: Option<f64>,
    /// Numerical threshold only. Randomization, an independent cohort and
    /// comparable completion rules still require experimental provenance.
    pub meets_target: bool,
}

#[derive(Default)]
struct Group {
    summary: Summary,
    active: BTreeMap<String, Vec<f64>>,
    operations: Vec<f64>,
    wall: Vec<f64>,
    previews: Vec<u64>,
}

fn median(values: &mut [f64]) -> Option<f64> {
    let n = values.len();
    if n == 0 {
        return None;
    }
    values.sort_unstable_by(f64::total_cmp);
    Some((values[(n - 1) / 2] + values[n / 2]) / 2.)
}

impl Group {
    fn insert(&mut self, row: &Event) -> Result<()> {
        ensure!(
            row.photos > 0
                && row.wrong_decisions <= row.photos
                && row.active_ms > 0
                && [
                    row.active_ms,
                    row.preview_wait_ms,
                    row.network_wait_ms,
                    row.interrupted_ms
                ]
                .iter()
                .chain(&row.preview_ms)
                .all(|&v| v <= row.wall_ms),
            "无效的整组计时"
        );
        ensure!(
            row.arm == Arm::Hybrid || (row.requests == 0 && row.estimated_micros == 0),
            "离线计时组不得包含云请求"
        );
        let s = &mut self.summary;
        s.events += 1;
        macro_rules! add {
            ($($name:ident),+) => {
                $(s.$name = s.$name.checked_add(row.$name).ok_or_else(|| anyhow::anyhow!("计时汇总溢出"))?;)+
            };
        }
        add!(
            photos,
            wrong_decisions,
            active_ms,
            wall_ms,
            preview_wait_ms,
            network_wait_ms,
            interrupted_ms,
            requests,
            estimated_micros
        );
        s.peak_ram_bytes = s.peak_ram_bytes.max(row.peak_ram_bytes);
        s.peak_vram_bytes = s.peak_vram_bytes.max(row.peak_vram_bytes);
        let per_100 = 100. / row.photos as f64;
        self.active
            .entry(row.stratum.clone())
            .or_default()
            .push(row.active_ms as f64 * per_100);
        self.operations.push(row.operations as f64 * per_100);
        self.wall.push(row.wall_ms as f64 * per_100);
        self.previews.extend_from_slice(&row.preview_ms);
        Ok(())
    }

    fn summarize(&mut self) {
        let s = &mut self.summary;
        s.missing_events = MIN_EVENTS.saturating_sub(s.events);
        s.median_active_ms_per_100 =
            median(&mut self.active.values().flatten().copied().collect::<Vec<_>>());
        s.median_operations_per_100 = median(&mut self.operations);
        s.median_wall_ms_per_100 = median(&mut self.wall);
        if !self.previews.is_empty() {
            self.previews.sort_unstable();
            s.preview_p95_ms =
                Some(self.previews[self.previews.len() - self.previews.len() / 20 - 1]);
        }
    }

    fn draw_median(&self, rng: &mut Draws) -> f64 {
        let mut draws = Vec::with_capacity(self.summary.events);
        for stratum in self.active.values() {
            for _ in 0..stratum.len() {
                draws.push(stratum[rng.index(stratum.len())]);
            }
        }
        median(&mut draws).unwrap() // called only for nonempty groups
    }
}

/// Events are randomly assigned by the study, not selected by task duration.
/// Preserve each arm's original counts per difficulty stratum and draw
/// independently. Missing strata suppress the effect estimate.
pub fn compare(rows: &[Event]) -> Result<Study> {
    let (mut manual, mut local, mut hybrid) =
        (Group::default(), Group::default(), Group::default());
    let mut seen = BTreeSet::new();
    let mut sorted: Vec<_> = rows.iter().collect();
    sorted.sort_unstable_by_key(|e| &e.event_id);
    for row in sorted {
        ensure!(
            !row.event_id.trim().is_empty()
                && !row.stratum.trim().is_empty()
                && seen.insert(&row.event_id),
            "计时事件或难度缺失，或重复使用同一事件"
        );
        match row.arm {
            Arm::Manual => manual.insert(row)?,
            Arm::Local => local.insert(row)?,
            Arm::Hybrid => hybrid.insert(row)?,
        }
    }
    manual.summarize();
    local.summarize();
    hybrid.summarize();
    let matched_strata = !manual.active.is_empty()
        && [&local, &hybrid].iter().all(|other| {
            manual.active.len() == other.active.len()
                && manual.active.iter().all(|(key, rows)| {
                    other
                        .active
                        .get(key)
                        .is_some_and(|group| group.len() == rows.len())
                })
        });
    let (saving, lower, upper) = if matched_strata {
        let saving = 1.
            - hybrid.summary.median_active_ms_per_100.unwrap()
                / manual.summary.median_active_ms_per_100.unwrap();
        let mut rng = Draws(1702);
        let (lo, hi) = bounds(
            (0..REPLICATES)
                .map(|_| 1. - hybrid.draw_median(&mut rng) / manual.draw_median(&mut rng))
                .collect(),
        );
        (Some(saving), Some(lo), Some(hi))
    } else {
        (None, None, None)
    };
    let meets_target = saving.is_some_and(|s| s + EPS >= 0.15)
        && [&manual, &local, &hybrid]
            .iter()
            .all(|g| g.summary.missing_events == 0);
    Ok(Study {
        manual: manual.summary,
        local: local.summary,
        hybrid: hybrid.summary,
        matched_strata,
        saving,
        lower,
        upper,
        meets_target,
    })
}
