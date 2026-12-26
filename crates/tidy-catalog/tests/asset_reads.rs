//! Check the batched reader against the catalog's canonical availability view.
mod common;
use anyhow::Result;
use rusqlite::Connection;
use std::fs;
use tidy_catalog::{Catalog, decisions::Query};

#[test]
fn batched_assets_match_availability_order_filters_and_page_boundaries() -> Result<()> {
    let root = common::tempdir()?;
    let index = root.path().join("index");
    let media = root.path().join("media");
    fs::create_dir(&index)?;
    fs::create_dir(&media)?;
    let catalog = Catalog::create(&index, &media)?;
    let db = Connection::open(index.join("catalog.sqlite"))?;
    db.execute_batch(
        "BEGIN;
        INSERT INTO files VALUES ('ok','sha1',42),('bad','sha2',0),('none','sha3',55);
        INSERT INTO locations VALUES ('ok','root','p','p','healthy',''),
                                     ('bad','root','q','q','missing','');
        INSERT INTO assets VALUES ('a',2,'complete','02','base',0),
            ('b',1,'complete','02','base',0),('c',1,'needs_review','01','base',0),
            ('d',1,'incomplete','03','base',0),('e',1,'complete','03','base',0),
            ('x',1,'retired','00','base',0),('z',1,'complete','04','base',0);
        INSERT INTO asset_versions SELECT asset_id,current_rev,'sig','[]','complete',0 FROM assets;
        INSERT INTO asset_versions VALUES ('a',1,'old','[]','complete',0);
        INSERT INTO decisions(asset_id,asset_rev,decision,favorite,change_seq)
            SELECT asset_id,asset_rev,CASE asset_id WHEN 'a' THEN 'keep' WHEN 'b' THEN 'select'
                WHEN 'z' THEN 'reject' ELSE 'pending' END,asset_id IN ('a','z'),0 FROM asset_versions;
        INSERT INTO asset_members VALUES
            ('a',1,'photo',0,'bad',1,'old.jpg','jpg',''),
            ('a',2,'sidecar',7,'none',0,'a.xmp','xmp','jpg'),
            ('a',2,'photo',2,'ok',1,'a.jpg','jpg',''),
            ('b',1,'photo',0,'ok',1,'b.jpg','jpg',''),
            ('b',1,'video',1,'bad',1,'b.mov','mov',''),
            ('c',1,'photo',0,'ok',1,'c.jpg','jpg',''),
            ('e',1,'photo',0,'none',1,'e.jpg','jpg',''),
            ('z',1,'photo',0,'bad',1,'z.jpg','jpg','');
        COMMIT;",
    )?;
    for (filter, oldest) in [
        ("all", "cabde"),
        ("pending", "cde"),
        ("keep", "a"),
        ("select", "b"),
        ("reject", "z"),
        ("favorite", "a"),
        ("review", "cbde"),
    ] {
        for sort in ["oldest", "newest"] {
            let mut query = Query {
                filter: filter.into(),
                sort: sort.into(),
                limit: 1,
                offset: 3,
                ..Query::default()
            };
            let assets = catalog.matching(&query)?;
            let ids: String = assets.iter().map(|a| a.asset_id.as_str()).collect();
            let expected: String = if sort == "oldest" {
                oldest.into()
            } else {
                oldest.chars().rev().collect()
            };
            assert_eq!(ids, expected, "{filter}/{sort}");
            for (offset, asset) in assets.iter().enumerate() {
                let (state, evidence): (String, String) = db.query_row(
                    "SELECT state,evidence FROM available_assets WHERE asset_id=?1",
                    [&asset.asset_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                assert_eq!((&asset.state, &asset.evidence), (&state, &evidence));
                assert_eq!(asset, &catalog.asset(&asset.asset_id)?);
                query.offset = offset;
                let page = catalog.page(&query)?;
                assert_eq!(page.total, assets.len());
                assert_eq!(page.items, std::slice::from_ref(asset));
            }
        }
    }
    let a = catalog.asset("a")?;
    assert_eq!(
        a.members.iter().map(|m| m.ordinal).collect::<Vec<_>>(),
        [2, 7]
    );
    assert_eq!(a.members[1].owner_ext, "jpg");
    assert_eq!(catalog.asset("b")?.members[1].bytes, 0);
    assert!(catalog.asset("d")?.members.is_empty());
    assert!(catalog.asset("x").is_err());
    assert!(
        catalog
            .matching(&Query {
                seq: Some(-1),
                ..Query::default()
            })
            .is_err()
    );
    assert!(catalog.matching(&Query::default()).is_ok());
    Ok(())
}
