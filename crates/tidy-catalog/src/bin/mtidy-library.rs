//! Minimal offline bench and recovery utility, independent of desktop state.
use anyhow::{Context, Result, bail, ensure};
use serde::de::DeserializeOwned;
use serde_json::{Value, json, to_value};
use std::{env, fs, path::Path};
use tidy_catalog::{
    Catalog,
    decisions::{Change, Query, Revision},
    export::ExportRequest,
    id,
};

const HELP: &str = "mtidy-library
  init ROOT MEDIA
  probe-upgrade ROOT MEDIA
  upgrade ROOT MEDIA PLAN_DIGEST
  stats ROOT MEDIA
  inventory ROOT MEDIA SOURCE [--operation-id ID]
  batches ROOT MEDIA
  items ROOT MEDIA BATCH_ID [OFFSET [LIMIT]]
  receive ROOT MEDIA SOURCE BATCH_ID [--operation-id ID]
  assemble ROOT MEDIA BATCH_ID
  page ROOT MEDIA [QUERY.json]
  decide ROOT MEDIA OPERATION_ID CHANGES.json
  confirm ROOT MEDIA OPERATION_ID REVISIONS.json
  plan ROOT MEDIA TARGET REQUEST.json [--operation-id ID]
  deliver ROOT MEDIA PLAN_ID DIGEST [--operation-id ID]
  snapshot ROOT MEDIA EMPTY_DIRECTORY [--operation-id ID]
  verify SNAPSHOT DIGEST
  restore SNAPSHOT DIGEST NEW_ROOT NEW_MEDIA [--json-only]

All directories must already exist. Use absolute source paths. Store the snapshot digest separately.
Upgrading prevents older builds from opening this index. Keep a separate backup of the originals.
probe-upgrade is read-only. To confirm, pass its digest to upgrade. The verified rollback copy
in ROOT (migration-v*-before.sqlite) covers the index only.
Legacy groups and preferences are retained. Prior exposures are unknown, so the old model must
be re-evaluated and historical events cannot be used for new independent trials.
items defaults to offset 0 and limit 100 (1–256).
Use a fixed operation ID before the first call and reuse it to retrieve a lost response.
Use a new ID to retry the remaining work in a partially completed batch.
Incomplete inventory, unsuccessful receipt, decision conflicts and delivery errors
produce a JSON report on stdout and a nonzero exit status.";

fn parse(args: &[String]) -> Result<(Vec<&str>, Option<&str>)> {
    let mut positional = Vec::new();
    let mut op = None;
    let mut iter = args.iter().map(String::as_str);
    while let Some(arg) = iter.next() {
        let value = if arg == "--operation-id" {
            iter.next().context("--operation-id 需要操作 ID")?
        } else if let Some(value) = arg.strip_prefix("--operation-id=") {
            value
        } else {
            positional.push(arg);
            continue;
        };
        ensure!(
            op.is_none() && !value.trim().is_empty() && value.len() <= 256,
            "操作 ID 无效或重复"
        );
        op = Some(value);
    }
    ensure!(
        op.is_none()
            || matches!(
                positional.first().copied(),
                Some("inventory" | "receive" | "plan" | "deliver" | "snapshot")
            ),
        HELP
    );
    Ok((positional, op))
}

fn read<T: DeserializeOwned>(path: &str) -> Result<T> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn run(args: &[&str], operation_id: Option<&str>) -> Result<Value> {
    match args {
        ["verify", dir, digest] => {
            return Ok(to_value(Catalog::verify_snapshot(Path::new(dir), digest)?)?);
        }
        ["restore", dir, digest, root, media, flags @ ..] => {
            ensure!(flags.is_empty() || flags == ["--json-only"], HELP);
            let c = Catalog::restore(
                Path::new(dir),
                digest,
                Path::new(root),
                Path::new(media),
                !flags.is_empty(),
            )?;
            return Ok(to_value(c.stats()?)?);
        }
        _ => {}
    }
    let [cmd, root, media, rest @ ..] = args else {
        bail!(HELP)
    };
    // Opening a library can reconcile it. Delay that until the
    // command, argument count and JSON input have been validated.
    let open = || Catalog::open(Path::new(root), Path::new(media));
    let op = || operation_id.map(str::to_owned).unwrap_or_else(id);
    Ok(match (*cmd, rest) {
        ("probe-upgrade", []) => {
            to_value(Catalog::probe_upgrade(Path::new(root), Path::new(media))?)?
        }
        ("upgrade", [digest]) => {
            to_value(Catalog::open_upgrading(Path::new(root), Path::new(media), digest)?.stats()?)?
        }
        ("init" | "stats", []) => {
            let c = if *cmd == "init" {
                Catalog::create(Path::new(root), Path::new(media))?
            } else {
                open()?
            };
            json!({"library_id":c.library_id(),"epoch":c.epoch(),"stats":c.stats()?})
        }
        ("inventory", [source]) => {
            to_value(open()?.inventory_source(&op(), Path::new(source), &Default::default())?)?
        }
        ("batches", []) => to_value(open()?.batches()?)?,
        ("items", [batch, options @ ..]) if options.len() <= 2 => {
            let offset = options.first().unwrap_or(&"0").parse::<u64>()?;
            let limit = options.get(1).unwrap_or(&"100").parse::<u64>()?;
            ensure!(
                offset <= i64::MAX as u64 && (1..=256).contains(&limit),
                "页码参数无效"
            );
            let c = open()?;
            c.import_report(batch)?;
            to_value(c.items(batch, offset, limit)?)?
        }
        ("receive", [source, batch]) => {
            to_value(open()?.start_import(&op(), batch, Path::new(source))?)?
        }
        ("assemble", [batch]) => to_value(open()?.assemble(batch)?)?,
        ("page", []) => to_value(open()?.page(&Query::default())?)?,
        ("page", [path]) => {
            let q = read::<Query>(path)?;
            to_value(open()?.page(&q)?)?
        }
        ("decide", [operation, path]) => {
            let changes = read::<Vec<Change>>(path)?;
            to_value(open()?.apply_decision(operation, &changes)?)?
        }
        ("confirm", [operation, path]) => {
            let revisions = read::<Vec<Revision>>(path)?;
            to_value(open()?.revise_assets(operation, &revisions)?)?
        }
        ("plan", [target, path]) => {
            let request = read::<ExportRequest>(path)?;
            to_value(open()?.plan_export(&op(), Path::new(target), &request)?)?
        }
        ("deliver", [plan, digest]) => to_value(open()?.commit_export(&op(), plan, digest)?)?,
        ("snapshot", [target]) => to_value(open()?.snapshot(&op(), Path::new(target))?)?,
        _ => bail!(HELP),
    })
}

fn status(command: &str, report: &Value) -> Result<()> {
    match command {
        "inventory" => ensure!(
            report["enumeration_complete"] == true
                && report["errors"] == 0
                && report["space_ok"] == true,
            "盘点有缺口、异常或空间不足，请查看报告"
        ),
        "receive" => ensure!(report["state"] == "succeeded", "接收未全部完成，请查看报告"),
        "decide" => ensure!(
            report["results"]
                .as_array()
                .is_some_and(|r| r.iter().all(|v| v["applied"] == true)),
            "部分决定未应用，请查看报告"
        ),
        "deliver" => ensure!(
            report["errors"].as_array().is_some_and(Vec::is_empty),
            "部分文件未交付，请重新预演"
        ),
        _ => {}
    }
    Ok(())
}

fn main() -> Result<()> {
    let raw = env::args_os()
        .skip(1)
        .map(|s| {
            s.into_string()
                .ok()
                .context("命令参数需要有效的 Unicode 字符")
        })
        .collect::<Result<Vec<_>>>()?;
    if raw.is_empty() || matches!(raw[0].as_str(), "--help" | "-h") {
        println!("{HELP}");
        return Ok(());
    }
    let (args, op) = parse(&raw)?;
    let result = run(&args, op)?;
    println!("{}", serde_json::to_string(&result)?);
    status(args[0], &result)
}
