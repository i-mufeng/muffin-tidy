//! Contract shared with the native host. Times are Unix seconds.
use super::*;
use crate::decisions::Revision;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_hit_tokens: Option<i64>,
    pub cache_miss_tokens: Option<i64>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
pub enum Verdict {
    Rank {
        v: u8,
        order: Vec<String>,
        evidence: Vec<Evidence>,
    },
    Abstain {
        v: u8,
        reason: Reason,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub id: String,
    pub view: String,
    pub tags: Vec<Tag>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Tag {
    ClearSubject,
    Occlusion,
    EyesClosed,
    NaturalExpression,
    Framing,
    PeakMoment,
    Blur,
    LittleDifference,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    TooSimilar,
    InsufficientDetail,
    NotComparable,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Limits {
    pub batch_micros: i64,
    pub day_micros: i64,
    pub day_requests: i64,
}
#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub configured: bool,
    pub enabled: bool,
    pub generation: i64,
    pub cache_generation: i64,
    pub limits: Limits,
    pub reserved_micros: i64,
    pub settled_micros: i64,
    pub unknown_micros: i64,
    pub reserved_count: i64,
    pub used_count: i64,
    pub remaining_micros: i64,
    pub remaining_count: i64,
    pub day: String,
    pub price_rev: String,
    pub quote_valid: bool,
    pub paused_reason: Option<String>,
    pub charges: Vec<Charge>,
    pub requests: Vec<RequestStatus>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Charge {
    pub attempt_id: String,
    pub plan_id: String,
    pub request_no: i64,
    pub budget_day: String,
    pub state: String,
    pub version: i64,
    pub reserved_micros: i64,
    pub settled_micros: Option<i64>,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestStatus {
    pub request_no: i64,
    pub plan_id: String,
    pub request_id: String,
    pub version: i64,
    pub state: String,
    pub reason: Option<String>,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Frozen {
    pub revision: Revision,
    pub file_id: String,
    pub sha256: String,
    pub role: String,
    pub ext: String,
    pub bytes: i64,
    pub members_digest: String,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    LocalOnly,
    CacheOnly,
    Send,
}
#[derive(Clone, Debug, Serialize)]
pub struct Group {
    pub members: Vec<Frozen>,
    pub jpeg_sha: Vec<String>,
    pub set_key: String,
    pub request_key: String,
    pub mode: Mode,
    pub refresh: bool,
    // Digest of accepted cache payload when cache_only.
    pub cache_digest: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Request {
    pub request_id: String,
    pub intent_key: String,
    pub reserved_micros: i64,
    pub group: Group,
}
#[derive(Clone, Debug, Serialize)]
pub struct Plan {
    pub plan_id: String,
    pub digest: String,
    pub seq: i64,
    pub generation: i64,
    pub expires_at: i64,
    pub requests: Vec<Request>,
    pub total_micros: i64,
    pub pilot: bool,
    pub(super) session_digest: String,
    pub(super) context_digest: String,
    pub(super) epoch: String,
    pub(super) library_id: String,
    pub(super) fence: i64,
    pub(super) created: i64,
}
#[derive(Debug)]
pub struct Claim {
    pub request_id: String,
    pub attempt_id: String,
    pub(super) plan_id: String,
    pub(super) plan_digest: String,
    pub(super) session_digest: String,
}
#[derive(Clone, Debug)]
pub struct Outcome {
    pub usage: Option<Usage>,
    pub verdict: Option<Verdict>,
    pub cache_digest: Option<String>,
    pub error: Option<Failure>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    Auth,
    Balance,
    RateLimit,
    Timeout,
    Transport,
    Contract,
    Invalid,
    Server,
    Parameters,
    Cancelled,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Adjustment {
    NotBilled,
    BillVerified,
}

impl Usage {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.prompt_tokens > 0 && self.completion_tokens >= 0,
            "无有效用量"
        );
        if let Some(n) = self.cache_hit_tokens {
            ensure!((0..=self.prompt_tokens).contains(&n), "缓存命中数无效")
        }
        if let Some(n) = self.cache_miss_tokens {
            ensure!((0..=self.prompt_tokens).contains(&n), "缓存未命中数无效")
        }
        if let (Some(a), Some(b)) = (self.cache_hit_tokens, self.cache_miss_tokens) {
            ensure!(
                a.checked_add(b) == Some(self.prompt_tokens),
                "输入用量不一致"
            );
        }
        self.prompt_tokens
            .checked_mul(2)
            .and_then(|n| n.checked_add(self.completion_tokens.checked_mul(8)?))
            .context("费用超出表示范围")?;
        Ok(())
    }
}
impl Verdict {
    pub fn validate(&self, images: usize) -> Result<()> {
        ensure!((2..=4).contains(&images), "仅支持两到四张封面");
        match self {
            Self::Abstain { v, .. } => ensure!(*v == 1, "响应版本不匹配"),
            Self::Rank { v, order, evidence } => {
                ensure!(
                    *v == 1 && order.len() == images && evidence.len() == images,
                    "未返回完整结果"
                );
                for label in &["A", "B", "C", "D"][..images] {
                    ensure!(
                        order.iter().filter(|s| s == label).count() == 1,
                        "顺序标签无效"
                    );
                    let item = evidence
                        .iter()
                        .find(|e| e.id == *label)
                        .context("缺少证据")?;
                    ensure!(
                        item.view == "cover"
                            && (1..=3).contains(&item.tags.len())
                            && item
                                .tags
                                .iter()
                                .enumerate()
                                .all(|(i, t)| !item.tags[..i].contains(t)),
                        "证据无效"
                    );
                }
            }
        }
        Ok(())
    }
}
