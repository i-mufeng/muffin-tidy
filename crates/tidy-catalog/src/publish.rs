//! A local publication ledger. Each call to advance_publication consumes at most
//! one remote step, so the UI can yield to a cancellation between requests.
use crate::{Catalog, decisions::Revision};
use serde::{Deserialize, Serialize};
use std::fs::File;

mod ledger;
mod media;
mod remap;
mod runner;

#[derive(Clone, Debug)]
pub enum Revocation {
    Plan,
    Item(String),
}
impl Revocation {
    fn item(&self) -> Option<&str> {
        match self {
            Self::Plan => None,
            Self::Item(key) => Some(key),
        }
    }
}
pub(crate) use ledger::{SCHEMA, reset_after_restore};

/// Non-secret settings. credential_rev is a fresh opaque ID on every rotation,
/// never an API key or its hash. API base includes the complete mount point.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Endpoint {
    pub destination_id: String,
    pub api_base: String,
    pub credential_rev: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Album {
    pub id: String,
    pub name: String,
    pub owner_id: String,
    /// Explicit proof of no other member, no sharing and no public link.
    pub private: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Photo,
    Video,
    Live,
    Huawei,
    Embedded,
    Raw,
}

/// Supplied by the native adapter from its tested contract matrix, never IPC.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Compatibility {
    pub contract: String,
    pub isolated: bool,
    pub server_restore_verified: bool,
    pub supported: Vec<Kind>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Probe {
    pub instance_id: String,
    pub version: String,
    pub account_id: String,
    pub partners_clear: bool,
    pub permissions_ok: bool,
    pub albums: Vec<Album>,
    pub compatibility: Compatibility,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Binding {
    pub endpoint: Endpoint,
    pub binding_rev: String,
    pub probe: Probe,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Part {
    pub file_id: String,
    pub source_identity: String,
    pub role: String,
    pub ext: String,
    pub bytes: u64,
    pub sha256: String,
    /// Lowercase hex for the adapter to convert to the server's wire encoding.
    pub sha1: String,
    /// Local pairing evidence only. Never send the identifier in a lookup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_id: Option<String>,
    /// Only a paired member with a replaced identifier has these fields.
    /// sha256 always describes the original and sha1 the upload body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_sha1: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_cid: Option<String>,
    /// Digests of the exact embedded MP4. The JPEG remains the only upload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedded_motion_sha1: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedded_motion_sha256: Option<String>,
    pub modified_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Candidate {
    pub item_id: String,
    #[serde(flatten)]
    pub revision: Revision,
    pub kind: Option<Kind>,
    pub parts: Vec<Part>,
    pub blocked: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Preview {
    pub plan_id: String,
    pub digest: String,
    pub binding_rev: String,
    pub destination_id: String,
    pub library_id: String,
    pub epoch: String,
    pub api_base: String,
    pub account_id: String,
    pub album: Album,
    pub expires_at: i64,
    pub items: Vec<Candidate>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Status {
    pub item_id: String,
    pub asset_id: String,
    pub state: String,
    pub revoked: bool,
    pub reason: Option<String>,
    pub remote_id: Option<String>,
    #[serde(default)]
    pub motion_id: Option<String>,
    pub checked_at: Option<i64>,
    pub next_run: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Report {
    pub plan: Preview,
    pub confirmed: bool,
    pub items: Vec<Status>,
}

#[derive(Clone, Debug)]
pub struct Check {
    pub file_id: String,
    pub sha1: String,
}

#[derive(Debug, Clone)]
pub enum Match {
    New,
    Existing(String),
    Trashed,
    Rejected,
}
#[derive(Debug, Clone)]
pub struct Checked {
    pub file_id: String,
    pub result: Match,
}

pub struct Upload<'a> {
    pub part: &'a Part,
    pub data: File,
    pub live_video_id: Option<&'a str>,
}
#[derive(Debug)]
pub struct Uploaded {
    pub remote_id: String,
    pub created: bool,
}

#[derive(Debug, Clone)]
pub struct RemoteAsset {
    pub remote_id: String,
    pub owner_id: String,
    pub sha1: String,
    pub available: bool,
    /// True for VIDEO, false for IMAGE. Reject unknown types in the adapter.
    pub video: bool,
    pub standalone: bool,
    pub private: bool,
    pub metadata_complete: bool,
    pub live_video_id: Option<String>,
    pub album_ids: Vec<String>,
}

/// Only RetryAfter and Unsent certify that a write has *not* taken effect.
/// No arbitrary transport errors, paths, secrets or body text reach the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Unknown,
    Denied,
    RetryAfter(u64),
    Unsent,
    Unsupported,
}
pub type Reply<T> = std::result::Result<T, Failure>;

/// Native implementations pin the connection and credential revision, perform
/// no automatic write retries and never follow redirects.
pub trait Transport {
    fn endpoint(&self) -> &Endpoint;
    fn probe(&mut self) -> Reply<Probe>;
    fn check(&mut self, items: &[Check]) -> Reply<Vec<Checked>>;
    fn upload(&mut self, input: Upload<'_>) -> Reply<Uploaded>;
    /// Includes complete album reverse membership and link/ownership proof.
    fn asset(&mut self, remote_id: &str) -> Reply<RemoteAsset>;
    fn add_to_album(&mut self, album_id: &str, remote_id: &str) -> Reply<()>;
    /// Must exclude collision with older assets, including metadata processing.
    fn dynamic_clear(&mut self, _kind: &Kind, _parts: &[Part]) -> Reply<bool> {
        Err(Failure::Unsupported)
    }
}
