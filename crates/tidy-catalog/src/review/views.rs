//! Each selected motion still belongs to exactly one already-frozen cover.
//! Its native provenance enters the grant, but billing collisions depend only
//! on the actual labelled image roles and content, not local file identities.
use super::*;
use members::valid_digest;

impl Group {
    /// Bind cache receipts to the labelled members and their precise views.
    /// Do not depend on a host reconstructing all its set-key inputs correctly.
    pub(super) fn scope_digest(&self) -> Result<String> {
        Ok(digest(&serde_json::to_vec(&(
            "p11-view-scope-v1",
            &self.members,
            &self.jpeg_sha,
            &self.frames,
        ))?))
    }

    /// Reconstruct eligible evidence from the exact choices frozen by the
    /// native preview. In particular removing f1 must never relabel f2.
    pub fn view_masks(&self) -> Result<Vec<u8>> {
        let count = self.jpeg_sha.len();
        ensure!(
            (2..=4).contains(&count)
                && self.frames.len() <= 2 * count
                && (self.members.len() == count
                    || (self.members.is_empty() && self.frames.is_empty())),
            "视图数量错误"
        );
        let mut masks = vec![0; count];
        for (n, frame) in self.frames.iter().enumerate() {
            let i = frame.asset_index;
            let owner = self.members.get(i).context("关键帧缺少归属")?;
            ensure!(
                matches!(owner.role.as_str(), "still" | "embedded")
                    && matches!(owner.ext.as_str(), "jpg" | "jpeg" | "heic")
                    && owner.motion_sha.as_ref() == Some(&frame.source_sha)
                    && valid_digest(&frame.source_sha)
                    && valid_digest(&frame.pixel_sha)
                    && valid_digest(&frame.jpeg_sha),
                "关键帧与动态成员不匹配"
            );
            ensure!(
                (1..=2).contains(&frame.slot)
                    && (0..=100_000_000).contains(&frame.pts_100ns)
                    && matches!(frame.rotation, 0 | 90 | 180 | 270)
                    && (1..=128).contains(&frame.decoder.len())
                    && frame.decoder.bytes().all(|b| b.is_ascii_graphic()),
                "关键帧参数无效"
            );
            if n > 0 {
                let previous = &self.frames[n - 1];
                ensure!(
                    (previous.asset_index, previous.slot) < (i, frame.slot),
                    "关键帧顺序无效或重复"
                );
                if previous.asset_index == i {
                    ensure!(
                        previous.pts_100ns < frame.pts_100ns
                            && previous.rotation == frame.rotation
                            && previous.decoder == frame.decoder
                            && previous.pixel_sha != frame.pixel_sha
                            && previous.jpeg_sha != frame.jpeg_sha,
                        "关键帧重复或来源不一致"
                    );
                }
            }
            masks[i] |= 1 << (frame.slot - 1);
        }
        Ok(masks)
    }

    pub(super) fn intent(&self, library: &str) -> Result<String> {
        self.view_masks()?;
        let mut contents = self
            .jpeg_sha
            .iter()
            .map(|cover| (cover, Vec::new()))
            .collect::<Vec<_>>();
        for frame in &self.frames {
            contents[frame.asset_index]
                .1
                .push((frame.slot, &frame.jpeg_sha));
        }
        for (i, (cover, frames)) in contents.iter().enumerate() {
            for (j, (earlier, other)) in contents[..i].iter().enumerate() {
                let pair = self.members.get(i).zip(self.members.get(j));
                let shared = pair.is_some_and(|(a, b)| a.sha256 == b.sha256);
                if shared || earlier == cover {
                    ensure!(
                        !frames.is_empty()
                            && !other.is_empty()
                            && pair.is_some_and(|(a, b)| a.motion_sha != b.motion_sha)
                            && other.iter().map(|v| v.1).ne(frames.iter().map(|v| v.1)),
                        "仅凭封面或所选帧无法区分"
                    );
                }
            }
        }
        // Preserve pending P10 cover-only intents across upgrades and key
        // rotation. Changing local metadata must not sidestep an unknown bill.
        if self.frames.is_empty() {
            let mut sorted = self.jpeg_sha.clone();
            sorted.sort_unstable();
            return Ok(digest(&serde_json::to_vec(&(
                "p10-cover-rank-v1",
                library,
                sorted,
            ))?));
        }
        contents.sort_unstable();
        Ok(digest(&serde_json::to_vec(&(
            "p11-frame-rank-v1",
            library,
            contents,
        ))?))
    }
}
