//! Deterministic, offline protocol fixtures. No network, personal files or API keys.
mod common;
use anyhow::Result;
use common::tempdir;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
};
use tempfile::TempDir;
use tidy_catalog::{
    Catalog,
    decisions::{Change, Query, Revision},
    id,
    publish::*,
};

struct Server {
    endpoint: Endpoint,
    proof: Probe,
    log: Vec<String>,
    checks: Vec<Vec<String>>,
    assets: HashMap<String, RemoteAsset>,
    answer: Option<Match>,
    rate: bool,
    upload_timeout: bool,
    add_timeout: bool,
    add_no_effect: bool,
    clear: bool,
    duplicate: bool,
    during: Option<Box<dyn FnOnce()>>,
    on_probe: Option<Box<dyn FnMut() -> Reply<()>>>,
}
impl Server {
    fn new() -> Self {
        let album = |id: &str| Album {
            id: id.into(),
            name: "same name".into(),
            owner_id: "me".into(),
            private: true,
        };
        Self {
            endpoint: Endpoint {
                destination_id: "primary".into(),
                api_base: "https://private.invalid:8443/one/api".into(),
                credential_rev: id(),
            },
            proof: Probe {
                instance_id: "isolated".into(),
                version: "mock-1".into(),
                account_id: "me".into(),
                partners_clear: true,
                permissions_ok: true,
                albums: vec![album("a"), album("b")],
                compatibility: Compatibility {
                    contract: "mock-v1".into(),
                    isolated: true,
                    server_restore_verified: false,
                    supported: vec![Kind::Photo, Kind::Video],
                },
            },
            log: vec![],
            checks: vec![],
            assets: HashMap::new(),
            answer: None,
            rate: false,
            upload_timeout: false,
            add_timeout: false,
            add_no_effect: false,
            clear: true,
            duplicate: false,
            during: None,
            on_probe: None,
        }
    }
    fn uploads(&self) -> usize {
        self.log.iter().filter(|s| s.starts_with("upload")).count()
    }
    fn additions(&self) -> usize {
        self.log.iter().filter(|s| s.starts_with("album")).count()
    }
}
impl Transport for Server {
    fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }
    fn probe(&mut self) -> Reply<Probe> {
        if let Some(hook) = &mut self.on_probe {
            hook()?;
        }
        Ok(self.proof.clone())
    }
    fn check(&mut self, items: &[Check]) -> Reply<Vec<Checked>> {
        self.log.push("check".into());
        self.checks
            .push(items.iter().map(|i| i.sha1.clone()).collect());
        if std::mem::take(&mut self.rate) {
            return Err(Failure::RetryAfter(60));
        }
        Ok(items
            .iter()
            .rev()
            .map(|i| {
                let hit = self.assets.values().find(|a| a.sha1 == i.sha1);
                Checked {
                    file_id: i.file_id.clone(),
                    result: self.answer.clone().unwrap_or_else(|| {
                        hit.map_or(Match::New, |a| Match::Existing(a.remote_id.clone()))
                    }),
                }
            })
            .collect())
    }
    fn upload(&mut self, mut input: Upload<'_>) -> Reply<Uploaded> {
        self.log.push(format!("upload-{}", input.part.role));
        if let Some(f) = self.during.take() {
            f()
        }
        let mut bytes = vec![];
        input.data.read_to_end(&mut bytes).unwrap();
        assert_eq!(
            hex::encode(Sha256::digest(&bytes)),
            *input
                .part
                .published_sha256
                .as_ref()
                .unwrap_or(&input.part.sha256)
        );
        assert_eq!(hex::encode(sha1::Sha1::digest(&bytes)), input.part.sha1);
        if let Some(cid) = &input.part.publication_cid {
            assert!(
                bytes
                    .windows(cid.len())
                    .any(|w| w.eq_ignore_ascii_case(cid.as_bytes()))
            );
            let original = input.part.content_id.as_deref().unwrap();
            assert!(
                !bytes
                    .windows(original.len())
                    .any(|w| w.eq_ignore_ascii_case(original.as_bytes()))
            );
        }
        let remote_id = id();
        let mut live_video_id = input.live_video_id.map(String::from);
        if let Some(video) = input.live_video_id {
            self.assets.get_mut(video).unwrap().standalone = false;
        } else if let Some(sha1) = &input.part.embedded_motion_sha1 {
            let video = id();
            self.assets.insert(
                video.clone(),
                RemoteAsset {
                    remote_id: video.clone(),
                    owner_id: "me".into(),
                    sha1: sha1.clone(),
                    available: true,
                    video: true,
                    standalone: false,
                    private: true,
                    metadata_complete: true,
                    live_video_id: None,
                    album_ids: vec![],
                },
            );
            live_video_id = Some(video);
        }
        self.assets.insert(
            remote_id.clone(),
            RemoteAsset {
                remote_id: remote_id.clone(),
                owner_id: "me".into(),
                sha1: input.part.sha1.clone(),
                available: true,
                video: matches!(input.part.role.as_str(), "video" | "motion"),
                standalone: true,
                private: true,
                metadata_complete: true,
                live_video_id,
                album_ids: vec![],
            },
        );
        if std::mem::take(&mut self.upload_timeout) {
            return Err(Failure::Unknown);
        }
        Ok(Uploaded {
            remote_id,
            created: !self.duplicate,
        })
    }
    fn asset(&mut self, id: &str) -> Reply<RemoteAsset> {
        self.log.push("read".into());
        self.assets.get(id).cloned().ok_or(Failure::Denied)
    }
    fn add_to_album(&mut self, album: &str, id: &str) -> Reply<()> {
        self.log.push(format!("album-{album}"));
        if !self.add_no_effect {
            self.assets
                .get_mut(id)
                .unwrap()
                .album_ids
                .push(album.into());
        }
        if std::mem::take(&mut self.add_timeout) {
            return Err(Failure::Unknown);
        }
        Ok(())
    }
    fn dynamic_clear(&mut self, _: &Kind, _: &[Part]) -> Reply<bool> {
        Ok(self.clear)
    }
}
struct Bench {
    c: Catalog,
    t: Server,
    rev: String,
    v: Vec<Revision>,
    _temp: TempDir,
}
impl Bench {
    fn new(n: usize) -> Result<Self> {
        Self::from_fixture(n, |_| Ok(()))
    }
    fn from_fixture(n: usize, prepare: impl FnOnce(&Path) -> Result<()>) -> Result<Self> {
        let temp = tempdir()?;
        let dir = |name: &str| -> Result<PathBuf> {
            let d = temp.path().join(name);
            fs::create_dir(&d)?;
            Ok(d)
        };
        let mut c = Catalog::create(&dir("index")?, &dir("media")?)?;
        let src = dir("source")?;
        if n == 0 {
            tidy_fixtures::populate("G04", &src);
        } else {
            for i in 0..n {
                let mut data = vec![
                    0xff, 0xd8, 0xff, 0xe0, 0, 4, 0, 0, 0xff, 0xd9, 0, 0, i as u8,
                ];
                data.resize(256, i as u8);
                fs::write(src.join(format!("{i}.jpg")), data)?;
            }
        }
        prepare(&src)?;
        let batch = c
            .inventory_source("scan", &src, &Default::default())?
            .batch_id;
        c.start_import("copy", &batch, &src)?;
        c.assemble(&batch)?;
        let mut v = vec![];
        for a in c.matching(&Query::default())? {
            let mut r = Revision {
                asset_id: a.asset_id,
                asset_rev: a.asset_rev,
                decision_rev: a.decision_rev,
            };
            if a.state != "complete" {
                let a = c.revise_assets(&id(), &[r.clone()])?;
                r.asset_id = a.asset_id;
                r.asset_rev = a.asset_rev;
                r.decision_rev = a.decision_rev;
            }
            change(&mut c, &mut r, "select")?;
            v.push(r);
        }
        assert_eq!(v.len(), n.max(1));
        let mut t = Server::new();
        let rev = c.bind_publication("bind", &mut t)?.binding_rev;
        Ok(Self {
            c,
            t,
            rev,
            v,
            _temp: temp,
        })
    }
    fn rebind(&mut self) -> Result<()> {
        self.rev = self.c.bind_publication(&id(), &mut self.t)?.binding_rev;
        Ok(())
    }
    fn enable(&mut self, kind: Kind) -> Result<()> {
        self.t.proof.compatibility.supported.push(kind);
        self.rebind()
    }
    fn preview(&mut self, album: &str) -> Result<Preview> {
        self.c.plan_publish(&id(), &self.rev, album, &self.v, 600)
    }
    fn start(&mut self, album: &str) -> Result<String> {
        let plan = self.preview(album)?;
        assert!(plan.items.iter().all(|i| i.blocked.is_none()), "{plan:?}");
        self.c.commit_publish(&id(), &plan.plan_id, &plan.digest)?;
        Ok(plan.plan_id)
    }
    fn step(&mut self, plan: &str) -> Result<String> {
        Ok(self.c.advance_publication(plan, &mut self.t)?.items[0]
            .state
            .clone())
    }
    fn reopen(self) -> Result<Self> {
        let root = self.c.root().to_owned();
        let media = self.c.media().to_owned();
        drop(self.c);
        Ok(Self {
            c: Catalog::open(&root, &media)?,
            ..self
        })
    }
    fn db(&self) -> Result<Connection> {
        Ok(Connection::open(self.c.root().join("catalog.sqlite"))?)
    }
}
fn change(c: &mut Catalog, v: &mut Revision, action: &str) -> Result<()> {
    let report = c.apply_decision(
        &id(),
        &[Change {
            asset_id: v.asset_id.clone(),
            asset_rev: v.asset_rev,
            decision_rev: v.decision_rev,
            action: action.into(),
            rating: None,
        }],
    )?;
    assert!(report.results[0].applied);
    v.decision_rev = report.results[0].decision_rev;
    Ok(())
}

#[test]
fn only_explicitly_confirmed_current_subset_can_disclose_checksums() -> Result<()> {
    let mut b = Bench::new(3)?;
    assert!(b.c.plan_publish(&id(), &b.rev, "a", &[], 300).is_err());
    assert!(b.preview("same name").is_err());
    let p = b.preview("a")?;
    assert!(b.c.advance_publication(&p.plan_id, &mut b.t).is_err());
    assert!(b.c.commit_publish(&id(), &p.plan_id, "wrong").is_err());
    let first = b.c.commit_publish("ok", &p.plan_id, &p.digest)?;
    assert_eq!(first, b.c.commit_publish("ok", &p.plan_id, &p.digest)?);
    let cancelled = &p.items[0];
    b.c.cancel_publication("cancel", &p.plan_id, Some(&cancelled.item_id))?;
    change(&mut b.c, &mut b.v[1], "favorite")?;
    assert!(b.t.log.is_empty());
    let r = b.c.advance_publication(&p.plan_id, &mut b.t)?;
    assert!(r.items[0].revoked && r.items[1].revoked);
    assert_eq!(r.items[2].state, "upload");
    assert_eq!(b.t.checks, vec![vec![p.items[2].parts[0].sha1.clone()]]);
    let p = b.preview("a")?;
    change(&mut b.c, &mut b.v[2], "keep")?;
    assert!(b.c.commit_publish("late", &p.plan_id, &p.digest).is_err());
    let blocked = b.preview("a")?;
    assert!(blocked.items[2].blocked.is_some());
    assert!(
        b.c.commit_publish("blocked", &blocked.plan_id, &blocked.digest)
            .is_err()
    );
    Ok(())
}
#[test]
fn endpoint_permissions_and_reselection_never_reactivate_old_consent() -> Result<()> {
    let mut b = Bench::new(1)?;
    let plan = b.start("a")?;
    change(&mut b.c, &mut b.v[0], "keep")?;
    let mut b = b.reopen()?;
    change(&mut b.c, &mut b.v[0], "select")?;
    assert_eq!(b.step(&plan)?, "cancelled");
    for (base, cred) in [
        ("https://private.invalid:9443/one/api", "cred1"),
        ("https://private.invalid:9443/two/api", "cred1"),
        ("https://private.invalid:9443/two/api", "cred2"),
    ] {
        let p = b.start("a")?;
        b.t.endpoint.api_base = base.into();
        b.t.endpoint.credential_rev = cred.into();
        assert!(b.step(&p).is_err());
        b.rebind()?;
        assert_eq!(b.step(&p)?, "cancelled");
    }
    for i in 0..6 {
        b.t.proof = Server::new().proof;
        b.rebind()?;
        let p = b.start("a")?;
        match i {
            0 => b.t.proof.instance_id = id(),
            1 => b.t.proof.version = id(),
            2 => b.t.proof.account_id = id(),
            3 => b.t.proof.partners_clear = false,
            4 => b.t.proof.permissions_ok = false,
            _ => b.t.proof.albums[0].private = false,
        }
        assert_eq!(b.step(&p)?, "cancelled");
    }
    b.t.proof = Server::new().proof;
    b.t.proof.compatibility.isolated = false;
    b.rebind()?;
    assert!(b.preview("a").is_err());
    assert!(b.t.log.is_empty());
    Ok(())
}

#[test]
fn cancel_one_album_after_upload_does_not_cancel_or_authorize_another() -> Result<()> {
    let mut b = Bench::new(1)?;
    let one = b.start("a")?;
    let two = b.start("b")?;
    assert_eq!(b.step(&one)?, "upload");
    assert_eq!(b.step(&one)?, "verify");
    assert_eq!(b.step(&one)?, "album");
    b.c.cancel_publication("stop", &one, None)?;
    assert_eq!(b.step(&one)?, "cancelled");
    assert_eq!(b.step(&two)?, "verify");
    assert_eq!(b.step(&two)?, "album");
    assert_eq!(b.step(&two)?, "postcheck");
    assert_eq!(b.step(&two)?, "verified");
    assert_eq!(b.step(&two)?, "verified");
    assert_eq!(b.t.uploads(), 1);
    assert_eq!(b.t.additions(), 1);
    assert!(!b.t.log.contains(&"album-a".into()));
    Ok(())
}

#[test]
fn upload_timeout_and_membership_timeout_are_read_only_after_restart() -> Result<()> {
    let mut b = Bench::new(1)?;
    let plan = b.start("a")?;
    b.t.upload_timeout = true;
    b.t.add_timeout = true;
    assert_eq!(b.step(&plan)?, "upload");
    assert_eq!(b.step(&plan)?, "reconciling");
    let mut b = b.reopen()?;
    assert_eq!(b.step(&plan)?, "verify");
    assert_eq!(b.step(&plan)?, "album");
    assert_eq!(b.step(&plan)?, "reconciling");
    let mut b = b.reopen()?;
    assert_eq!(b.step(&plan)?, "verified");
    assert_eq!((b.t.uploads(), b.t.additions()), (1, 1));
    Ok(())
}

#[test]
fn rollback_to_snapshot_rejects_original_confirmation() -> Result<()> {
    let mut b = Bench::new(1)?;
    let plan = b.start("a")?;
    b.step(&plan)?;
    b.step(&plan)?;
    let copy = tempdir()?;
    let s = b.c.snapshot("snapshot", copy.path())?;
    let root = tempdir()?;
    let media = tempdir()?;
    let mut c = Catalog::restore(copy.path(), &s.digest, root.path(), media.path(), true)?;
    assert!(c.publication_targets()?.is_empty());
    assert!(c.advance_publication(&plan, &mut b.t).is_err());
    assert!(c.publication(&plan)?.items[0].revoked);
    assert_eq!(b.t.additions(), 0);
    Ok(())
}

#[test]
fn same_length_replacement_and_mid_request_changes_never_send_other_bytes() -> Result<()> {
    let mut b = Bench::new(1)?;
    let plan = b.start("a")?;
    let file_id = b.c.publication(&plan)?.plan.items[0].parts[0]
        .file_id
        .clone();
    let path = b.c.file_path(&file_id)?;
    let mtime = filetime::FileTime::from_last_modification_time(&path.metadata()?);
    let old = fs::read(&path)?;
    fs::write(&path, vec![9; old.len()])?;
    filetime::set_file_mtime(&path, mtime)?;
    assert_eq!(b.step(&plan)?, "needs_review");
    assert!(b.t.log.is_empty());
    fs::write(&path, old)?;
    let next = b.start("b")?;
    assert_eq!(b.step(&next)?, "upload");
    b.t.during = Some(Box::new(move || {
        fs::write(path, b"replaced after claim").unwrap()
    }));
    assert_eq!(b.step(&next)?, "verify");
    assert_eq!(b.step(&next)?, "needs_review");
    assert_eq!(b.t.uploads(), 1);
    assert_eq!(b.t.additions(), 0);
    Ok(())
}

#[test]
fn dynamic_members_need_separate_proof_and_never_rebind_an_existing_clip() -> Result<()> {
    for case in [
        "success",
        "collision",
        "timeout",
        "late",
        "duplicate",
        "rebound",
        "still_interrupted",
        "old",
    ] {
        let mut b = Bench::new(0)?;
        assert!(b.preview("a")?.items[0].blocked.is_some());
        b.t.proof.compatibility.supported.push(Kind::Live);
        b.rebind()?;
        let plan = b.start("a")?;
        if case == "collision" {
            b.t.clear = false;
            assert_eq!(b.step(&plan)?, "needs_review");
            assert!(b.t.log.is_empty());
            continue;
        }
        if case == "old" {
            let p = b.c.publication(&plan)?.plan;
            let remote_id = id();
            b.t.assets.insert(
                remote_id.clone(),
                RemoteAsset {
                    remote_id,
                    owner_id: "me".into(),
                    sha1: p.items[0].parts[1].sha1.clone(),
                    available: true,
                    video: true,
                    standalone: true,
                    private: true,
                    metadata_complete: true,
                    live_video_id: None,
                    album_ids: vec!["old".into()],
                },
            );
            assert_eq!(b.step(&plan)?, "needs_review");
            assert_eq!(b.t.uploads(), 0);
            continue;
        }
        assert_eq!(b.step(&plan)?, "motion");
        b.t.upload_timeout = case == "timeout";
        b.t.duplicate = case == "duplicate";
        if b.t.upload_timeout || b.t.duplicate {
            assert_eq!(b.step(&plan)?, "needs_review");
            assert_eq!(b.step(&plan)?, "needs_review");
            assert_eq!(b.t.uploads(), 1);
            assert_eq!(b.t.additions(), 0);
            continue;
        }
        assert_eq!(b.step(&plan)?, "video_check");
        assert_eq!(b.step(&plan)?, "upload");
        if case == "still_interrupted" {
            b.db()?.execute("UPDATE publish_items SET state='inflight',step='upload',lease_until=0 WHERE state='upload'",[])?;
            let mut b = b.reopen()?;
            assert_eq!(b.step(&plan)?, "needs_review");
            assert_eq!((b.t.uploads(), b.t.additions()), (1, 0));
            continue;
        }
        assert_eq!(b.step(&plan)?, "verify");
        assert_eq!(b.step(&plan)?, "album");
        if case == "late" {
            b.t.clear = false;
            assert_eq!(b.step(&plan)?, "needs_review");
            assert_eq!(b.t.additions(), 0);
            continue;
        }
        assert_eq!(b.step(&plan)?, "postcheck");
        if case == "rebound" {
            b.t.assets
                .values_mut()
                .find(|a| a.standalone)
                .unwrap()
                .live_video_id = Some(id());
            assert_eq!(b.step(&plan)?, "needs_review");
            continue;
        }
        assert_eq!(b.step(&plan)?, "verified");
        assert_eq!((b.t.uploads(), b.t.additions()), (2, 1));
        assert_eq!(&b.t.log[0..3], ["check", "check", "upload-motion"]);
    }
    Ok(())
}

#[test]
fn late_independent_motion_copy_withdraws_dynamic_eligibility() -> Result<()> {
    let mut b = Bench::new(0)?;
    b.t.proof.compatibility.supported.push(Kind::Live);
    b.rebind()?;
    let plan = b.start("a")?;
    let original = b.preview("a")?;
    let src = tempdir()?;
    fs::copy(
        b._temp.path().join("source/live.mov"),
        src.path().join("other.mov"),
    )?;
    let batch =
        b.c.inventory_source("other", src.path(), &Default::default())?
            .batch_id;
    b.c.start_import("accept", &batch, src.path())?;
    b.c.assemble(&batch)?;
    assert!(
        b.c.commit_publish("late", &original.plan_id, &original.digest)
            .is_err()
    );
    assert_eq!(b.step(&plan)?, "needs_review");
    assert!(b.t.log.is_empty());
    Ok(())
}

fn mp4(src: &Path) -> Result<Vec<u8>> {
    let mut movie = fs::read(src.join("live.mov"))?;
    movie[8..12].copy_from_slice(b"mp42");
    movie[16..20].copy_from_slice(b"isom");
    fs::remove_file(src.join("live.mov"))?;
    Ok(movie)
}

fn embedded(src: &Path) -> Result<Vec<u8>> {
    let clip = mp4(src)?;
    let xmp = format!(
        "http://ns.adobe.com/xap/1.0/\0<x GCamera:MicroVideo=\"1\" GCamera:MicroVideoOffset=\"{}\"/>",
        clip.len()
    );
    let mut jpg = b"\xff\xd8\xff\xe1".to_vec();
    jpg.extend(((xmp.len() + 2) as u16).to_be_bytes());
    jpg.extend(xmp.as_bytes());
    jpg.extend(b"\xff\xda\0\x02\x01\xff\xd9");
    jpg.extend(&clip);
    fs::write(src.join("live.jpg"), jpg)?;
    Ok(clip)
}

#[test]
fn live_heic_and_huawei_publish_the_image_then_reuse_only_the_verified_pair() -> Result<()> {
    for kind in [Kind::Live, Kind::Huawei] {
        let mut b = Bench::from_fixture(0, |src| {
            if kind == Kind::Live {
                fs::remove_file(src.join("live.jpg"))?;
                fs::write(src.join("live.heic"), b"\0\0\0\x14ftypheic\0\0\0\0heic")?;
            } else {
                fs::rename(src.join("live.jpg"), src.join("LPO-100.jpg"))?;
                fs::write(src.join("LPO-100.mp4"), mp4(src)?)?;
            }
            Ok(())
        })?;
        b.enable(kind.clone())?;
        let plan = b.start("a")?;
        assert_eq!(b.c.publication(&plan)?.plan.items[0].kind, Some(kind));
        assert_eq!(b.step(&plan)?, "motion");
        assert_eq!(b.step(&plan)?, "video_check");
        let first = b.c.publication(&plan)?.items.remove(0);
        assert!(first.remote_id.is_none());
        let clip = first.motion_id.unwrap();
        assert!(b.t.assets[&clip].standalone);
        let mut b = b.reopen()?;
        for state in ["upload", "verify", "album", "postcheck", "verified"] {
            assert_eq!(b.step(&plan)?, state);
        }
        let status = b.c.publication(&plan)?.items.remove(0);
        let still = status.remote_id.unwrap();
        assert_eq!(status.motion_id.as_ref(), Some(&clip));
        assert_eq!(b.t.assets[&still].live_video_id.as_ref(), Some(&clip));
        assert!(!b.t.assets[&clip].standalone);
        assert!(b.t.assets[&clip].album_ids.is_empty());
        let later = b.start("b")?;
        for state in ["verify", "album", "postcheck", "verified"] {
            assert_eq!(b.step(&later)?, state);
        }
        assert_eq!(b.t.assets[&still].album_ids, ["a", "b"]);
        assert_eq!((b.t.uploads(), b.t.additions()), (2, 2));
    }
    Ok(())
}

#[test]
fn embedded_upload_preserves_the_whole_jpeg_and_pins_the_exact_extracted_clip() -> Result<()> {
    let mut clip = vec![];
    let mut b = Bench::from_fixture(0, |src| {
        clip = embedded(src)?;
        Ok(())
    })?;
    b.enable(Kind::Embedded)?;
    let plan = b.start("a")?;
    let candidate = b.c.publication(&plan)?.plan.items.remove(0);
    assert_eq!(candidate.kind, Some(Kind::Embedded));
    assert_eq!(candidate.parts.len(), 1);
    let part = &candidate.parts[0];
    let wire = hex::encode(sha1::Sha1::digest(&clip));
    assert_eq!(part.embedded_motion_sha1.as_ref(), Some(&wire));
    assert_eq!(
        part.embedded_motion_sha256,
        Some(hex::encode(Sha256::digest(&clip)))
    );
    assert!(b.t.checks.is_empty());
    assert_eq!(b.step(&plan)?, "upload");
    assert_eq!(b.t.checks[0], [part.sha1.clone(), wire]);
    assert_eq!(b.step(&plan)?, "verify");
    let still = b.c.publication(&plan)?.items[0].remote_id.clone().unwrap();
    let motion = b.t.assets[&still].live_video_id.clone().unwrap();
    b.t.assets.get_mut(&motion).unwrap().metadata_complete = false;
    assert_eq!(b.step(&plan)?, "verify");
    assert_eq!(b.t.additions(), 0);
    b.t.assets.get_mut(&motion).unwrap().metadata_complete = true;
    b.db()?.execute("UPDATE publish_items SET next_run=0", [])?;
    assert_eq!(b.step(&plan)?, "album");
    let mut b = b.reopen()?;
    assert_eq!(
        b.c.publication(&plan)?.items[0].motion_id.as_ref(),
        Some(&motion)
    );
    assert_eq!(b.step(&plan)?, "postcheck");
    assert_eq!(b.step(&plan)?, "verified");
    let later = b.start("b")?;
    assert_eq!(b.step(&later)?, "verify");
    assert_eq!(
        b.c.publication(&later)?.items[0].motion_id.as_ref(),
        Some(&motion)
    );
    assert_eq!(b.step(&later)?, "album");
    let mut other = b.t.assets[&motion].clone();
    other.remote_id = id();
    b.t.assets.get_mut(&still).unwrap().live_video_id = Some(other.remote_id.clone());
    b.t.assets.insert(other.remote_id.clone(), other);
    assert_eq!(b.step(&later)?, "needs_review");
    assert_eq!((b.t.uploads(), b.t.additions()), (1, 1));
    Ok(())
}

#[test]
fn embedded_clip_collision_or_wrong_extraction_never_enters_an_album() -> Result<()> {
    for case in [
        "local", "late", "checksum", "type", "owner", "visible", "album", "nested",
    ] {
        let mut clip = vec![];
        let mut b = Bench::from_fixture(0, |src| {
            clip = embedded(src)?;
            Ok(())
        })?;
        b.enable(Kind::Embedded)?;
        let plan = b.start("a")?;
        if case == "local" {
            let extra = tempdir()?;
            fs::write(extra.path().join("extra.mp4"), clip)?;
            let batch =
                b.c.inventory_source("extra", extra.path(), &Default::default())?
                    .batch_id;
            b.c.start_import("accept", &batch, extra.path())?;
            b.c.assemble(&batch)?;
            assert_eq!(b.step(&plan)?, "needs_review");
            assert!(b.t.log.is_empty());
            continue;
        }
        assert_eq!(b.step(&plan)?, "upload");
        if case == "late" {
            let video = id();
            b.t.assets.insert(
                video.clone(),
                RemoteAsset {
                    remote_id: video.clone(),
                    owner_id: "me".into(),
                    sha1: hex::encode(sha1::Sha1::digest(&clip)),
                    available: true,
                    video: true,
                    standalone: true,
                    private: true,
                    metadata_complete: true,
                    live_video_id: None,
                    album_ids: vec!["old".into()],
                },
            );
            assert_eq!(b.step(&plan)?, "needs_review");
            assert_eq!(b.t.uploads(), 0);
            assert!(b.t.assets[&video].standalone);
            continue;
        }
        assert_eq!(b.step(&plan)?, "verify");
        let video = b.t.assets.values_mut().find(|a| a.video).unwrap();
        match case {
            "checksum" => video.sha1 = "wrong".into(),
            "type" => video.video = false,
            "owner" => video.owner_id = "other".into(),
            "visible" => video.standalone = true,
            "album" => video.album_ids.push("elsewhere".into()),
            "nested" => video.live_video_id = Some(id()),
            _ => unreachable!(),
        }
        assert_eq!(b.step(&plan)?, "needs_review");
        assert_eq!(b.t.additions(), 0);
    }
    Ok(())
}

const SOURCE_ID: &str = "A641BF52-F74B-47A0-9044-B0C66FC83B1D";

fn identified(src: &Path, sample: &str) -> Result<()> {
    let samples = tempdir()?;
    tidy_fixtures::populate("G02", samples.path());
    // Extend the pinned fixture's eight-byte nonstandard ID into a UUID.
    for ext in ["jpg", "mov"] {
        let mut bytes = fs::read(samples.path().join(format!("{sample}/id.{ext}")))?;
        let old = b"repeated";
        let index = bytes.windows(old.len()).position(|w| w == old).unwrap();
        let delta = SOURCE_ID.len() - old.len();
        if ext == "jpg" {
            let length = u16::from_be_bytes(bytes[10..12].try_into()?);
            bytes[10..12].copy_from_slice(&(length + delta as u16).to_be_bytes());
        } else {
            for tag in [b"moov", b"meta", b"ilst", b"data"] {
                let start = bytes.windows(4).position(|w| w == tag).unwrap() - 4;
                let length = u32::from_be_bytes(bytes[start..start + 4].try_into()?);
                bytes[start..start + 4].copy_from_slice(&(length + delta as u32).to_be_bytes());
                if tag == b"data" {
                    let length = u32::from_be_bytes(bytes[start - 8..start - 4].try_into()?);
                    bytes[start - 8..start - 4]
                        .copy_from_slice(&(length + delta as u32).to_be_bytes());
                }
            }
        }
        bytes.splice(index..index + old.len(), SOURCE_ID.bytes());
        fs::write(src.join(format!("live.{ext}")), bytes)?;
    }
    Ok(())
}

#[test]
fn native_identifier_is_replaced_in_staging_only_and_stays_stable_across_plans() -> Result<()> {
    let mut b = Bench::from_fixture(0, |src| identified(src, "one"))?;
    b.enable(Kind::Live)?;
    let plan = b.start("a")?;
    let parts = b.c.publication(&plan)?.plan.items.remove(0).parts;
    let replacement = parts[0].publication_cid.as_deref().unwrap();
    assert!(!replacement.eq_ignore_ascii_case(SOURCE_ID));
    assert_eq!(parts[1].publication_cid.as_deref(), Some(replacement));
    for part in &parts {
        assert_ne!(part.original_sha1.as_ref().unwrap(), &part.sha1);
        assert_ne!(part.published_sha256.as_ref().unwrap(), &part.sha256);
    }
    for state in [
        "motion",
        "video_check",
        "upload",
        "verify",
        "album",
        "postcheck",
        "verified",
    ] {
        assert_eq!(b.step(&plan)?, state);
    }
    assert_eq!(b.t.checks[0].len(), 4);
    for part in &parts {
        assert!(b.t.checks[0].contains(part.original_sha1.as_ref().unwrap()));
        let original = fs::read(b.c.file_path(&part.file_id)?)?;
        assert_eq!(hex::encode(Sha256::digest(&original)), part.sha256);
    }
    let mut b = b.reopen()?;
    let second = b.start("b")?;
    assert_eq!(b.c.publication(&second)?.plan.items[0].parts, parts);
    for state in ["verify", "album", "postcheck", "verified"] {
        assert_eq!(b.step(&second)?, state);
    }
    assert_eq!(b.t.uploads(), 2);
    let mut other = Bench::from_fixture(0, |src| identified(src, "two"))?;
    other.enable(Kind::Live)?;
    assert_ne!(
        other.preview("a")?.items[0].parts[0].publication_cid,
        parts[0].publication_cid
    );
    Ok(())
}

#[test]
fn native_pair_cannot_hide_an_independent_original_or_accept_an_unverified_identifier() -> Result<()>
{
    let mut b = Bench::from_fixture(0, |src| identified(src, "one"))?;
    b.enable(Kind::Live)?;
    let plan = b.start("a")?;
    let original = b.c.publication(&plan)?.plan.items[0].parts[1]
        .original_sha1
        .clone()
        .unwrap();
    let video = id();
    b.t.assets.insert(
        video.clone(),
        RemoteAsset {
            remote_id: video.clone(),
            owner_id: "me".into(),
            sha1: original,
            available: true,
            video: true,
            standalone: true,
            private: true,
            metadata_complete: true,
            live_video_id: None,
            album_ids: vec!["existing".into()],
        },
    );
    assert_eq!(b.step(&plan)?, "needs_review");
    assert_eq!(b.t.uploads(), 0);
    assert!(b.t.assets[&video].standalone);
    let samples = tempdir()?;
    tidy_fixtures::populate("G02", samples.path());
    let mut invalid = Bench::from_fixture(0, |src| {
        for ext in ["jpg", "mov"] {
            fs::copy(
                samples.path().join(format!("one/id.{ext}")),
                src.join(format!("live.{ext}")),
            )?;
        }
        Ok(())
    })?;
    invalid.enable(Kind::Live)?;
    assert!(invalid.preview("a")?.items[0].blocked.is_some());
    Ok(())
}

#[test]
fn same_identifier_in_a_later_asset_blocks_even_without_byte_overlap() -> Result<()> {
    let mut b = Bench::from_fixture(0, |src| identified(src, "one"))?;
    b.enable(Kind::Live)?;
    let plan = b.start("a")?;
    assert!(
        b.c.publication(&plan)?.plan.items[0]
            .parts
            .iter()
            .all(|p| p.content_id.as_deref() == Some(SOURCE_ID))
    );
    let samples = tempdir()?;
    let second = samples.path().canonicalize()?;
    identified(&second, "two")?;
    let batch =
        b.c.inventory_source("second", &second, &Default::default())?
            .batch_id;
    b.c.start_import("accept", &batch, &second)?;
    b.c.assemble(&batch)?;
    assert!(
        b.preview("a")?.items[0]
            .blocked
            .as_ref()
            .is_some_and(|s| s.contains("标识"))
    );
    assert_eq!(b.step(&plan)?, "needs_review");
    assert!(b.t.log.is_empty());
    Ok(())
}

#[test]
fn dynamic_representation_excludes_raw_and_sidecars() -> Result<()> {
    for kind in [Kind::Live, Kind::Embedded] {
        let mut b = Bench::from_fixture(0, |src| {
            if kind == Kind::Embedded {
                embedded(src)?;
            }
            fs::write(src.join("live.dng"), b"II*\0a synthetic negative")?;
            fs::write(src.join("live.jpg.xmp"), b"sidecar")?;
            Ok(())
        })?;
        b.enable(kind.clone())?;
        let plan = b.start("a")?;
        let candidate = b.c.publication(&plan)?.plan.items.remove(0);
        assert_eq!(candidate.kind, Some(kind));
        assert!(
            candidate
                .parts
                .iter()
                .all(|p| !matches!(p.role.as_str(), "sidecar" | "raw"))
        );
        assert_eq!(
            b.c.asset(&candidate.revision.asset_id)?.members.len(),
            candidate.parts.len() + 2
        );
    }
    Ok(())
}

#[test]
fn two_images_with_the_same_motion_cannot_compete_during_async_extraction() -> Result<()> {
    let mut b = Bench::from_fixture(2, |src| {
        let source = tempdir()?;
        tidy_fixtures::populate("G04", source.path());
        let clip = embedded(source.path())?;
        let mut image = fs::read(source.path().join("live.jpg"))?;
        fs::write(src.join("0.jpg"), &image)?;
        let entropy = image.len() - clip.len() - 3;
        image[entropy] ^= 1;
        fs::write(src.join("1.jpg"), image)?;
        Ok(())
    })?;
    b.enable(Kind::Embedded)?;
    assert!(b.preview("a")?.items.iter().all(|i| i.blocked.is_some()));
    let other = b.v.pop().unwrap();
    let plan = b.start("a")?;
    b.v[0] = other;
    let competing = b.start("b")?;
    assert_eq!(b.step(&plan)?, "upload");
    assert_eq!(b.step(&competing)?, "upload");
    assert_eq!(b.step(&plan)?, "verify");
    b.t.assets.retain(|_, a| !a.video);
    assert_eq!(b.step(&competing)?, "needs_review");
    assert_eq!(b.t.uploads(), 1);
    Ok(())
}

#[test]
fn lost_embedded_response_reconciles_only_the_exact_pair_after_restart() -> Result<()> {
    let mut b = Bench::from_fixture(0, |src| embedded(src).map(drop))?;
    b.enable(Kind::Embedded)?;
    let plan = b.start("a")?;
    assert_eq!(b.step(&plan)?, "upload");
    b.t.upload_timeout = true;
    assert_eq!(b.step(&plan)?, "reconciling");
    let mut b = b.reopen()?;
    for state in ["verify", "album", "postcheck", "verified"] {
        assert_eq!(b.step(&plan)?, state);
    }
    let status = b.c.publication(&plan)?.items.remove(0);
    assert_eq!(
        b.t.assets[&status.remote_id.unwrap()].live_video_id,
        status.motion_id
    );
    assert_eq!((b.t.uploads(), b.t.additions()), (1, 1));
    Ok(())
}

#[test]
fn only_the_identified_member_changes_when_its_confirmed_partner_has_no_id() -> Result<()> {
    for unmarked in ["jpg", "mov"] {
        let mut b = Bench::from_fixture(0, |src| {
            let plain = src.join(format!("live.{unmarked}"));
            let bytes = fs::read(&plain)?;
            identified(src, "one")?;
            fs::write(plain, bytes)?;
            Ok(())
        })?;
        b.enable(Kind::Live)?;
        let plan = b.start("a")?;
        for part in &b.c.publication(&plan)?.plan.items[0].parts {
            assert_eq!(part.ext != unmarked, part.publication_cid.is_some());
            assert_eq!(part.ext != unmarked, part.original_sha1.is_some());
            assert_eq!(part.ext != unmarked, part.published_sha256.is_some());
        }
        for state in [
            "motion",
            "video_check",
            "upload",
            "verify",
            "album",
            "postcheck",
            "verified",
        ] {
            assert_eq!(b.step(&plan)?, state);
        }
        assert_eq!(b.t.checks[0].len(), 3);
        assert_eq!(b.t.uploads(), 2);
    }
    Ok(())
}

#[test]
fn slow_video_metadata_stays_read_only_until_the_clip_is_ready() -> Result<()> {
    let mut b = Bench::new(0)?;
    b.enable(Kind::Live)?;
    let plan = b.start("a")?;
    assert_eq!(b.step(&plan)?, "motion");
    assert_eq!(b.step(&plan)?, "video_check");
    let video = b.c.publication(&plan)?.items[0].motion_id.clone().unwrap();
    b.t.assets.get_mut(&video).unwrap().metadata_complete = false;
    for _ in 0..5 {
        assert_eq!(b.step(&plan)?, "video_check");
        assert!(b.c.publication(&plan)?.items[0].next_run > 0);
        b.db()?.execute("UPDATE publish_items SET next_run=0", [])?;
    }
    assert_eq!((b.t.uploads(), b.t.additions()), (1, 0));
    b.t.assets.get_mut(&video).unwrap().metadata_complete = true;
    for state in ["upload", "verify", "album", "postcheck", "verified"] {
        assert_eq!(b.step(&plan)?, state);
    }
    Ok(())
}

#[test]
fn once_motion_is_written_still_timeout_or_reuse_cannot_rebind_it() -> Result<()> {
    for case in [
        "timeout",
        "standalone",
        "wrong_type",
        "already_paired",
        "late_duplicate",
    ] {
        let mut b = Bench::new(0)?;
        b.enable(Kind::Live)?;
        let plan = b.start("a")?;
        for state in ["motion", "video_check", "upload"] {
            assert_eq!(b.step(&plan)?, state);
        }
        let clip = b.c.publication(&plan)?.items[0].motion_id.clone().unwrap();
        let video = b.t.assets.get_mut(&clip).unwrap();
        match case {
            "timeout" => b.t.upload_timeout = true,
            "standalone" => video.album_ids.push("old".into()),
            "wrong_type" => video.video = false,
            "already_paired" => video.standalone = false,
            "late_duplicate" => {
                let mut still = video.clone();
                still.remote_id = id();
                still.video = false;
                still.sha1 = b.c.publication(&plan)?.plan.items[0].parts[0].sha1.clone();
                b.t.assets.insert(still.remote_id.clone(), still);
            }
            _ => unreachable!(),
        }
        assert_eq!(b.step(&plan)?, "needs_review");
        let mut b = b.reopen()?;
        assert_eq!(b.step(&plan)?, "needs_review");
        assert_eq!(b.t.uploads(), if case == "timeout" { 2 } else { 1 });
        assert_eq!(b.t.additions(), 0);
        assert_eq!(
            b.c.publication(&plan)?.items[0].motion_id.as_ref(),
            Some(&clip)
        );
    }
    Ok(())
}
#[test]
fn ambiguous_and_partial_results_do_not_trigger_blind_retries() -> Result<()> {
    let mut b = Bench::new(1)?;
    let p = b.start("a")?;
    b.t.rate = true;
    let r = b.c.advance_publication(&p, &mut b.t)?;
    assert!(r.items[0].next_run > chrono::Utc::now().timestamp());
    b.step(&p)?;
    assert_eq!(b.t.checks.len(), 1);
    b.db()?.execute("UPDATE publish_items SET next_run=0", [])?;
    b.t.answer = Some(Match::Trashed);
    assert_eq!(b.step(&p)?, "needs_review");
    assert_eq!(b.t.uploads(), 0);
    let plan = b.start("b")?;
    b.t.answer = None;
    b.t.add_no_effect = true;
    for state in ["upload", "verify", "album", "postcheck"] {
        assert_eq!(b.step(&plan)?, state);
    }
    for _ in 0..5 {
        b.db()?.execute("UPDATE publish_items SET next_run=0", [])?;
        b.step(&plan)?;
    }
    assert_eq!(b.step(&plan)?, "needs_review");
    assert_eq!(b.t.additions(), 1);
    b.t.assets.values_mut().next().unwrap().private = false;
    let p = b.start("a")?;
    assert_eq!(b.step(&p)?, "verify");
    assert_eq!(b.step(&p)?, "needs_review");
    assert_eq!((b.t.uploads(), b.t.additions()), (1, 1));
    Ok(())
}

#[test]
fn single_revocation_during_probe_stops_before_claim_and_preserves_siblings() -> Result<()> {
    use std::{cell::Cell, rc::Rc};
    let mut b = Bench::new(2)?;
    let plan = b.start("a")?;
    let preview = b.c.publication(&plan)?.plan;
    let cancel = preview.items[0].item_id.clone();
    let signal = Rc::new(Cell::new(false));
    let probe = Rc::clone(&signal);
    b.t.on_probe = Some(Box::new(move || {
        probe.set(true);
        Ok(())
    }));
    let result = b.c.advance_publication_scoped(&plan, &mut b.t, || {
        signal.get().then(|| Revocation::Item(cancel.clone()))
    })?;
    assert!(b.t.log.is_empty() && b.t.checks.is_empty());
    assert!(result.items[0].revoked && !result.items[1].revoked);
    b.c.advance_publication(&plan, &mut b.t)?;
    assert_eq!(
        b.t.checks,
        vec![vec![preview.items[1].parts[0].sha1.clone()]]
    );
    Ok(())
}

#[test]
fn item_withdrawn_during_dynamic_reprobe_never_discloses_any_checksum() -> Result<()> {
    use std::{cell::Cell, rc::Rc};
    for index in [0, 1] {
        let mut b = Bench::from_fixture(2, |src| {
            let pair = tempdir()?;
            identified(pair.path(), "one")?;
            for ext in ["jpg", "mov"] {
                fs::copy(
                    pair.path().join(format!("live.{ext}")),
                    src.join(format!("0.{ext}")),
                )?;
            }
            let photo = tempdir()?;
            tidy_fixtures::populate("G04", photo.path());
            embedded(photo.path())?;
            fs::copy(photo.path().join("live.jpg"), src.join("1.jpg"))?;
            Ok(())
        })?;
        b.t.proof
            .compatibility
            .supported
            .extend([Kind::Live, Kind::Embedded]);
        b.rebind()?;
        let plan = b.start("a")?;
        let preview = b.c.publication(&plan)?.plan;
        let withdrawn = &preview.items[index];
        let sibling = &preview.items[1 - index];
        let count = Rc::new(Cell::new(0));
        let calls = Rc::clone(&count);
        b.t.on_probe = Some(Box::new(move || {
            calls.set(calls.get() + 1);
            Ok(())
        }));
        let r = b.c.advance_publication_scoped(&plan, &mut b.t, || {
            (count.get() == 2).then(|| Revocation::Item(withdrawn.item_id.clone()))
        })?;
        assert_eq!(count.get(), 2);
        assert!(b.t.checks.is_empty());
        assert!(r.items[index].revoked);
        assert_eq!(r.items[index].state, "cancelled");
        assert_eq!(r.items[1 - index].state, "queued");
        assert!(!r.items[1 - index].revoked);
        let mut b = b.reopen()?;
        b.c.advance_publication(&plan, &mut b.t)?;
        let mut expected: Vec<_> = sibling.parts.iter().map(|p| p.sha1.clone()).collect();
        expected.extend(
            sibling
                .parts
                .iter()
                .filter_map(|p| p.embedded_motion_sha1.clone()),
        );
        expected.extend(sibling.parts.iter().filter_map(|p| p.original_sha1.clone()));
        assert_eq!(b.t.checks, vec![expected]);
    }
    Ok(())
}

#[test]
fn transient_reprobe_backoff_never_discloses_or_repeats_an_upload() -> Result<()> {
    for fail_at in [2, 3] {
        let mut b = Bench::new(0)?;
        b.enable(Kind::Live)?;
        let plan = b.start("a")?;
        assert_eq!(b.step(&plan)?, "motion");
        let mut calls = 0;
        b.t.on_probe = Some(Box::new(move || {
            calls += 1;
            if calls == fail_at {
                Err(Failure::RetryAfter(60))
            } else {
                Ok(())
            }
        }));
        let state = b.c.advance_publication(&plan, &mut b.t)?;
        assert_eq!(state.items[0].state, "motion");
        assert!(state.items[0].next_run > 0);
        let expected_checks = fail_at - 1;
        let mut b = b.reopen()?;
        assert_eq!(b.step(&plan)?, "motion");
        assert_eq!(b.t.checks.len(), expected_checks);
        assert_eq!(b.t.uploads(), 0);
        b.db()?.execute("UPDATE publish_items SET next_run=0", [])?;
        assert_eq!(b.step(&plan)?, "video_check");
        assert_eq!(b.t.uploads(), 1);
    }
    Ok(())
}

#[test]
fn inconsistent_motion_step_never_panics_or_sends() -> Result<()> {
    for step in ["motion", "video_check"] {
        let mut b = Bench::new(1)?;
        let plan = b.start("a")?;
        b.db()?
            .execute("UPDATE publish_items SET state=?", [step])?;
        assert!(b.step(&plan).is_err());
        assert!(b.t.log.is_empty());
    }
    Ok(())
}

#[test]
fn failed_dynamic_preflight_only_releases_claims_before_the_upload() -> Result<()> {
    for fail_at in [2, 3] {
        let mut b = Bench::new(0)?;
        b.enable(Kind::Live)?;
        let plan = b.start("a")?;
        assert_eq!(b.step(&plan)?, "motion");
        let mut calls = 0;
        b.t.on_probe = Some(Box::new(move || {
            calls += 1;
            if calls == fail_at {
                Err(Failure::Unknown)
            } else {
                Ok(())
            }
        }));
        assert_eq!(b.step(&plan)?, "needs_review");
        assert_eq!(b.t.uploads(), 0);
        let mut b = b.reopen()?;
        let fresh = b.start("a")?;
        assert_eq!(b.step(&fresh)?, "motion");
        b.t.upload_timeout = true;
        assert_eq!(b.step(&fresh)?, "needs_review");
        assert_eq!(b.t.uploads(), 1);
        // No receipt was obtained. Even if the duplicate index lags, a
        // subsequent plan must not repeat the potentially successful write.
        b.t.assets.clear();
        let another = b.start("a")?;
        assert_eq!(b.step(&another)?, "motion");
        assert_eq!(b.step(&another)?, "needs_review");
        assert_eq!(b.t.uploads(), 1);
    }
    Ok(())
}

#[test]
fn preclaim_cancellation_expiry_lost_worker_and_late_receipt_are_fenced() -> Result<()> {
    let mut b = Bench::new(1)?;
    let plan = b.start("a")?;
    let r = b.c.advance_publication_with(&plan, &mut b.t, || true)?;
    assert!(r.items[0].revoked);
    let plan = b.start("a")?;
    b.db()?
        .execute("UPDATE publish_plans SET expires_at=0", [])?;
    assert_eq!(b.step(&plan)?, "cancelled");
    assert!(b.t.log.is_empty());
    let plan = b.start("a")?;
    assert_eq!(b.step(&plan)?, "upload");
    let db = b.db()?;
    b.t.during = Some(Box::new(move || {
        db.execute(
            "UPDATE publish_items SET lease_until=0 WHERE state='inflight'",
            [],
        )
        .unwrap();
    }));
    assert_eq!(b.step(&plan)?, "reconciling");
    assert!(b.c.publication(&plan)?.items[0].remote_id.is_none());
    assert_eq!(b.step(&plan)?, "verify");
    assert_eq!(b.step(&plan)?, "album");
    b.db()?.execute("UPDATE publish_items SET state='inflight',step='album',lease_until=9223372036854775807 WHERE state='album'",[])?;
    let mut b = b.reopen()?;
    assert_eq!(b.step(&plan)?, "reconciling");
    assert_eq!(b.t.additions(), 0);
    Ok(())
}
