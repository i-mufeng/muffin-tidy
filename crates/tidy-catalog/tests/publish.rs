//! Deterministic, offline protocol fixtures. No network, personal files or API keys.
mod common;
use anyhow::Result;
use common::tempdir;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, fs, io::Read, path::PathBuf};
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
    on_probe: Option<Box<dyn FnOnce()>>,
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
        if let Some(hook) = self.on_probe.take() {
            hook();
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
        assert_eq!(hex::encode(Sha256::digest(&bytes)), input.part.sha256);
        assert_eq!(hex::encode(sha1::Sha1::digest(&bytes)), input.part.sha1);
        let remote_id = id();
        if let Some(video) = input.live_video_id {
            self.assets.get_mut(video).unwrap().standalone = false;
        }
        self.assets.insert(
            remote_id.clone(),
            RemoteAsset {
                remote_id: remote_id.clone(),
                owner_id: "me".into(),
                sha1: input.part.sha1.clone(),
                available: true,
                standalone: true,
                private: true,
                metadata_complete: true,
                live_video_id: input.live_video_id.map(String::from),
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
        assert_eq!(&b.t.log[0..2], ["check", "upload-motion"]);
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
    b.t.on_probe = Some(Box::new(move || probe.set(true)));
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
