//! All pixels are luma bytes after correcting orientation. No decoding occurs here.
use super::{Frame, digest};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

/// Cache only the derived statistics and an optional normalized descriptor.
/// The device label is used for equality and never stored verbatim.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Visual {
    pub device: Option<String>,
    width: u32,
    height: u32,
    orientation: u8,
    difference: u64,
    average: u64,
    blocks: Vec<u8>,
    pub factors: Option<[f64; 3]>,
    pub reason: String,
    embedding: Vec<f32>,
}

pub(super) fn extract(frame: Option<&Frame>) -> Result<Option<Visual>> {
    let Some(f) = frame else { return Ok(None) };
    let (width, height) = (f.width as usize, f.height as usize);
    ensure!(
        (1..=1024).contains(&width)
            && (1..=1024).contains(&height)
            && f.luma.len() == width * height,
        "分析缩略图尺寸或像素数量无效"
    );
    ensure!((1..=8).contains(&f.orientation), "分析缩略图方向无效");
    ensure!(
        f.embedding.len() <= 2048 && f.embedding.iter().all(|x| x.is_finite()),
        "特征维度或数值无效"
    );
    let mut embedding = f.embedding.clone();
    if !embedding.is_empty() {
        let norm = embedding
            .iter()
            .map(|&x| f64::from(x).powi(2))
            .sum::<f64>()
            .sqrt();
        ensure!(norm > f64::EPSILON, "特征向量无效");
        for x in &mut embedding {
            *x = (f64::from(*x) / norm) as f32;
        }
    }
    let mut visual = Visual {
        device: f
            .device
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| digest(s.as_bytes())),
        width: f.width,
        height: f.height,
        orientation: f.orientation,
        difference: 0,
        average: 0,
        blocks: vec![],
        factors: None,
        reason: String::new(),
        embedding,
    };
    if width.min(height) < 16 {
        visual.reason = "缩略图太小，无法可靠比较".into();
        return Ok(Some(visual));
    }
    let mut sums = [0u32; 72];
    let mut counts = [0u32; 72];
    let (mut sum, mut sum_sq, mut clipped, mut edges) = (0u64, 0u64, 0usize, 0u64);
    for (i, &y) in f.luma.iter().enumerate() {
        let (col, row) = (i % width, i / width);
        let cell = (row * 8 / height) * 9 + col * 9 / width;
        sums[cell] += u32::from(y);
        counts[cell] += 1;
        sum += u64::from(y);
        sum_sq += u64::from(y) * u64::from(y);
        clipped += usize::from(!(5..=250).contains(&y));
        if col > 0 && row > 0 && col + 1 < width && row + 1 < height {
            let edge = 4 * i32::from(y)
                - [i - 1, i + 1, i - width, i + width]
                    .map(|n| i32::from(f.luma[n]))
                    .iter()
                    .sum::<i32>();
            edges += u64::from(edge.unsigned_abs().min(255));
        }
    }
    let n = f.luma.len() as f64;
    let mean = sum as f64 / n;
    let deviation = (sum_sq as f64 / n - mean * mean).max(0.).sqrt();
    let sharpness = (edges as f64 / ((width - 2) * (height - 2)) as f64 / 52.).min(1.);
    if !(18.0..=239.0).contains(&mean) || deviation < 8. || sharpness < 0.015 {
        visual.reason = "曝光极端、纹理不足或刻意虚化，需人工判断".into();
        return Ok(Some(visual));
    }
    let exposure = (1. - (mean - 127.5).abs() / 160.) * (1. - clipped as f64 / n);
    let contrast = (deviation / 65.).min(1.);
    visual.factors = Some([sharpness, exposure, contrast]);
    visual.reason = format!(
        "清晰度 {:.0} · 曝光 {:.0} · 对比度 {:.0}",
        sharpness * 100.,
        exposure * 100.,
        contrast * 100.
    );
    visual.blocks = sums
        .iter()
        .zip(counts)
        .map(|(sum, n)| (sum / n) as u8)
        .collect();
    for row in visual.blocks.chunks_exact(9) {
        for pair in row.windows(2) {
            visual.difference = (visual.difference << 1) | u64::from(pair[0] > pair[1]);
            visual.average = (visual.average << 1) | u64::from(f64::from(pair[0]) >= mean);
        }
    }
    Ok(Some(visual))
}

impl Visual {
    /// A valid JSON null is a cached decoder failure. Malformed entries must
    /// instead behave like cache misses, including during incremental analysis.
    pub fn cached(value: rusqlite::types::ValueRef<'_>) -> Option<Option<Self>> {
        let bytes = value.as_bytes().ok()?;
        // Even a 2048-component descriptor fits comfortably in this bound.
        // Check the borrowed SQLite value before allocating a Rust copy.
        if bytes.len() > 65_536 {
            return None;
        }
        Self::decode(bytes).ok()
    }

    fn decode(bytes: &[u8]) -> Result<Option<Self>> {
        let visual: Option<Self> = serde_json::from_slice(bytes)?;
        if let Some(v) = &visual {
            ensure!(
                (1..=1024).contains(&v.width)
                    && (1..=1024).contains(&v.height)
                    && (1..=8).contains(&v.orientation)
                    && v.embedding.len() <= 2048
                    && v.embedding.iter().all(|x| x.is_finite())
                    && v.factors.is_none_or(|f| {
                        v.width.min(v.height) >= 16
                            && v.blocks.len() == 72
                            && f.into_iter().all(|x| (0.0..=1.0).contains(&x))
                    }),
                "本地分析缓存无效"
            );
        }
        Ok(visual)
    }

    pub fn near(&self, other: &Self, unknown_time: bool) -> bool {
        let limit = if unknown_time { 6 } else { 10 };
        if self.factors.is_none()
            || other.factors.is_none()
            || self.blocks.len() != 72
            || other.blocks.len() != 72
            || (self.difference ^ other.difference).count_ones() > limit
            || (self.average ^ other.average).count_ones() > limit
        {
            return false;
        }
        // A portrait and a landscape may share a hash despite framing changes.
        let aspect = |v: &Self| f64::from(v.width) / f64::from(v.height);
        if !(0.92..=1.08).contains(&(aspect(self) / aspect(other))) {
            return false;
        }
        let distance: u32 = self
            .blocks
            .iter()
            .zip(&other.blocks)
            .map(|(a, b)| u32::from(a.abs_diff(*b)))
            .sum();
        if distance > 72 * if unknown_time { 18 } else { 28 } {
            return false;
        }
        if !self.embedding.is_empty() && !other.embedding.is_empty() {
            let cosine: f32 = self
                .embedding
                .iter()
                .zip(&other.embedding)
                .map(|(a, b)| a * b)
                .sum();
            return self.embedding.len() == other.embedding.len() && cosine >= 0.92;
        }
        true
    }
}
