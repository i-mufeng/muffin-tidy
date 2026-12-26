use super::*;
use std::time::Instant;

fn catalog() -> Result<(tempfile::TempDir, Catalog)> {
    let root = tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir())?)?;
    let index = root.path().join("index");
    let media = root.path().join("media");
    std::fs::create_dir(&index)?;
    std::fs::create_dir(&media)?;
    let catalog = Catalog::create(&index, &media)?;
    let db = catalog.conn.unchecked_transaction()?;
    db.execute_batch(
        "CREATE TEMP TABLE samples AS
         WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<1024)
         SELECT n,printf('%04d',n) id,printf('%064x',n) sha,printf('%04d',CASE WHEN n=16 THEN 15 ELSE n END) still,
                datetime('2025-01-01','+'||((n/8)*20)||' seconds') taken FROM seq;
         INSERT INTO files SELECT id,sha,1024 FROM samples;
         INSERT INTO imports(batch_id,source_ref,source_identity,source_verify,enumeration_state,state)
            VALUES('z','one','first','verified','complete','complete'),
                  ('a','two','second','verified','complete','complete');
         INSERT INTO import_items(item_id,batch_id,source_relpath,kind,bytes,source_verify,hidden,outcome,file_id)
            SELECT id,'z',id||'.jpg','photo',1024,'verified',0,'copied',id FROM samples WHERE n!=8 ORDER BY n DESC;
         INSERT INTO import_items(item_id,batch_id,source_relpath,kind,bytes,source_verify,hidden,outcome,file_id)
            VALUES('dup','a','f.jpg','photo',1024,'verified',0,'copied','0001'),
                  ('gap','z','!','other',1024,'verified',0,'ignored',NULL),
                  ('again','z','z','photo',1024,'verified',0,'copied','0001');
         INSERT INTO assets SELECT id,2,CASE n WHEN 9 THEN 'needs_review' ELSE 'complete' END,
            CASE n WHEN 10 THEN '' ELSE taken END,'synthetic',0 FROM samples;
         INSERT INTO asset_versions SELECT id,1,sha,'[]','complete',0 FROM samples;
         INSERT INTO asset_versions SELECT id,2,sha,
             CASE n WHEN 7 THEN '[]' WHEN 11 THEN json_array(json_object('file_id','other'),
                 json_object('file_id',still,'meta',json_object('source','Original','offset',3600)))
             ELSE json_array(json_object('file_id',still,'meta',json_object(
                 'source',CASE n%3 WHEN 0 THEN 'FileModified' ELSE 'Original' END,
                 'offset',CASE n%2 WHEN 0 THEN -3600 END))) END,'complete',0 FROM samples;
         INSERT INTO asset_members SELECT id,2,'photo',0,still,1,id||'.jpg','jpg','' FROM samples;
         INSERT INTO decisions(asset_id,asset_rev,change_seq,decision)
            SELECT id,2,0,CASE WHEN n BETWEEN 20 AND 40 THEN 'reject' ELSE 'pending' END FROM samples;
         INSERT INTO analysis_groups VALUES('pin','0013',0);
         INSERT INTO analysis_members VALUES('pin','0012',2),('pin','0013',2),('pin','0014',1);"
    )?;
    db.execute(
        "INSERT INTO locations SELECT id,?,id,id,'healthy','2025-01-01' FROM samples",
        [catalog.root_id()],
    )?;
    let profile = Profile::default();
    let visual = serde_json::json!({"device":null,"width":640,"height":400,"orientation":1,
        "difference":0,"average":0,"blocks":vec![100;72],"factors":[0.7,0.8,0.6],
        "reason":"fixture","embedding":[]});
    db.execute(
        "INSERT INTO analysis_cache SELECT id,CASE n WHEN 2 THEN 'stale' ELSE sha END,
            CASE n WHEN 3 THEN 'other' ELSE ? END,CASE n WHEN 4 THEN 'other' ELSE ? END,
            CASE n WHEN 5 THEN 'null' WHEN 6 THEN 'bad' ELSE ? END,NULL FROM samples",
        params![
            profile.model_id,
            profile.preprocessing_rev,
            visual.to_string()
        ],
    )?;
    db.commit()?;
    Ok((root, catalog))
}

#[test]
fn stats_follow_exposure_external_commits_and_rolled_back_writes() -> Result<()> {
    let (root, catalog) = catalog()?;
    let initial = catalog.stats()?;
    assert!(!initial.pending_changes);
    catalog.vision_candidates(&Query::default(), &Profile::default())?;
    let exposed = catalog.stats()?;
    assert_eq!(exposed.assets, initial.assets);
    assert!(exposed.pending_changes && exposed.exposure_seq > initial.exposure_seq);
    let tx = catalog.conn.unchecked_transaction()?;
    tx.execute("DELETE FROM locations WHERE file_id='0012'", [])?;
    assert_eq!(catalog.stats()?.incomplete, initial.incomplete + 1);
    tx.rollback()?;
    assert_eq!(catalog.stats()?.incomplete, initial.incomplete);

    let other = Connection::open(root.path().join("index/catalog.sqlite"))?;
    other.execute("DELETE FROM locations WHERE file_id='0012'", [])?;
    catalog.vision_candidates(&Query::default(), &Profile::default())?;
    assert_eq!(catalog.stats()?.incomplete, initial.incomplete + 1);
    catalog
        .conn
        .execute("DELETE FROM locations WHERE file_id='0013'", [])?;
    catalog.vision_candidates(&Query::default(), &Profile::default())?;
    assert_eq!(catalog.stats()?.incomplete, initial.incomplete + 2);
    Ok(())
}

#[test]
fn missing_provenance_does_not_retain_unrelated_imports() -> Result<()> {
    let (_root, catalog) = catalog()?;
    let ids = HashMap::from([("unlinked", 0), ("0001", 1)]);
    let mut files = [bulk::File::default(), bulk::File::default()];
    let batches = bulk::imports(&catalog.conn, &ids, &mut files)?;
    assert_eq!(batches, [("z".to_owned(), "first".to_owned())]);
    Ok(())
}

#[test]
fn first_page_and_cached_pages_equal_full_projection_in_both_directions() -> Result<()> {
    let (_root, catalog) = catalog()?;
    let db = &catalog.conn;
    // Hide one required file, leave a second asset without members, and add
    // enough reimports to exceed the old 4x sparse-history threshold.
    db.execute_batch(
        "DELETE FROM locations WHERE file_id='0012';
         DELETE FROM asset_members WHERE asset_id='0010';
         INSERT INTO import_items(item_id,batch_id,source_relpath,kind,bytes,source_verify,hidden,outcome,file_id)
            SELECT k||id,'a',k||id||'.jpg','photo',1024,'verified',0,'copied',id
            FROM samples CROSS JOIN (SELECT 'aa' k UNION ALL SELECT 'bb' UNION ALL SELECT 'cc' UNION ALL SELECT 'dd');"
    )?;
    let profile = Profile::default();
    for sort in ["oldest", "newest"] {
        let mut query = Query {
            sort: sort.into(),
            limit: 37,
            ..Query::default()
        };
        let assets = catalog.matching(&query)?;
        let (rows, manual) = indexed(db, assets, &profile, None, true)?;
        let groups = groups(&rows, manual);
        let analyzed = rows.iter().filter(|r| r.card.score.is_some()).count();
        let tx = db.unchecked_transaction()?;
        assert!(membership(&tx, &query, &profile)?.is_some());
        tx.commit()?;
        for offset in (0..groups.len())
            .step_by(query.limit)
            .chain([0, usize::MAX])
        {
            query.offset = offset;
            let page = catalog.vision_candidates(&query, &profile)?;
            assert_eq!((page.total, page.analyzed), (groups.len(), analyzed));
            let expected = groups.iter().skip(offset).take(query.limit);
            assert_eq!(page.groups.len(), expected.len());
            for (mut actual, group) in page.groups.into_iter().zip(expected) {
                assert!(!actual.snapshot_id.is_empty());
                actual.snapshot_id.clear();
                let reference = shortlist::project(&rows, group.clone(), false)?;
                assert_eq!(
                    serde_json::to_vec(&actual)?,
                    serde_json::to_vec(&reference)?
                );
            }
        }
    }
    Ok(())
}

#[test]
fn dense_and_indexed_grouping_agree_on_all_members() -> Result<()> {
    let (_root, catalog) = catalog()?;
    let db = &catalog.conn;
    let assets = catalog.matching(&Query::default())?;
    assert!(bulk::worth_scan(db, assets.len())?);
    assert!(!bulk::worth_scan(db, 12)?);
    for (use_manual, weights) in [(true, None), (false, Some([0.2, 0.3, 0.5]))] {
        let profile = Profile::default();
        let start = Instant::now();
        let (reference, manual) = indexed(db, assets.clone(), &profile, weights, use_manual)?;
        let index_time = start.elapsed();
        let expected = groups(&reference, manual);
        let start = Instant::now();
        let (actual, registered) = bulk::load(db, assets.clone(), &profile, weights, use_manual)?;
        eprintln!(
            "{} assets, indexed {index_time:?}, dense {:?}",
            assets.len(),
            start.elapsed()
        );
        let found = groups(&actual, registered);
        assert_eq!(reference.len(), actual.len());
        for (a, b) in reference.iter().zip(&actual) {
            let describe = |s: &Scene| {
                (
                    s.batch.clone(),
                    s.device.clone(),
                    s.timestamp,
                    s.fallback,
                    s.ordinal,
                )
            };
            assert_eq!(
                a.scene.as_ref().map(describe),
                b.scene.as_ref().map(describe),
                "{}",
                a.card.asset.asset_id
            );
        }
        assert_eq!(found.len(), expected.len());
        for (a, b) in expected.into_iter().zip(found) {
            assert_eq!(a.indices, b.indices);
            assert_eq!(
                serde_json::to_vec(&a.assemble(&reference)?)?,
                serde_json::to_vec(&b.assemble(&actual)?)?
            );
        }
    }
    Ok(())
}
