use super::*;

fn dynamic(w: &Work) -> bool {
    matches!(w.c.kind, Some(Kind::Live | Kind::Huawei | Kind::Embedded))
}

fn current(t: &mut dyn Transport, b: &Binding, p: &Preview) -> bool {
    t.endpoint() == &b.endpoint
        && t.probe().is_ok_and(|q| {
            ledger::same_binding(b, &q)
                && ledger::private_album(&q, &p.album.id).is_ok_and(|a| a == p.album)
        })
        && t.endpoint() == &b.endpoint
}

fn eligible(t: &mut dyn Transport, w: &Work) -> bool {
    !dynamic(w)
        || w.c
            .kind
            .as_ref()
            .is_some_and(|k| t.dynamic_clear(k, &w.c.parts) == Ok(true))
}

fn pair_match(w: &Work, results: &HashMap<String, Match>) -> Outcome {
    let mut ids = Vec::new();
    for (part, k) in w.c.parts.iter().zip(&w.known) {
        match results.get(&part.file_id) {
            Some(Match::Existing(id))
                if !id.is_empty()
                    && k.mapping.as_ref().is_none_or(|r| r == id)
                    && !ids.contains(id) =>
            {
                ids.push(id.clone())
            }
            Some(Match::New) if k.mapping.is_none() => {}
            Some(Match::Trashed) => return Outcome::Review("已在回收站，未自动恢复"),
            _ => return Outcome::Review("查重回执缺失、拒绝或既有映射已变化"),
        }
    }
    if ids.len() == w.c.parts.len() {
        Outcome::Checked(ids)
    } else if w.step == "reconciling" {
        Outcome::Retry("上传结果尚未可见，仅进行查询", 1)
    } else if ids.is_empty() {
        Outcome::Upload
    } else {
        Outcome::Review("实况成员仅部分命中，不重绑已有内容")
    }
}

fn check(
    work: &[Work],
    t: &mut dyn Transport,
    b: &Binding,
    p: &Preview,
    cancel: &impl Fn() -> bool,
) -> Vec<Outcome> {
    let mut request = Vec::new();
    let mut enabled = HashSet::new();
    for w in work {
        if !cancel() && t.endpoint() == &b.endpoint && eligible(t, w) {
            enabled.insert(w.c.item_id.as_str());
            for part in &w.c.parts {
                request.push(Check {
                    file_id: part.file_id.clone(),
                    sha1: part.sha1.clone(),
                });
            }
        }
    }
    if request.is_empty()
        || t.endpoint() != &b.endpoint
        || p.expires_at <= now()
        || cancel()
        || (work.iter().any(dynamic) && (!current(t, b, p) || cancel() || p.expires_at <= now()))
    {
        return work
            .iter()
            .map(|_| Outcome::Review("已取消或动态兼容性未确认"))
            .collect();
    }
    let results = match t.check(&request) {
        Ok(rows) => {
            let mut by_file = HashMap::new();
            for row in rows {
                if !request.iter().any(|r| r.file_id == row.file_id)
                    || by_file.insert(row.file_id, row.result).is_some()
                {
                    return work
                        .iter()
                        .map(|_| Outcome::Review("批量回执包含重复或未知成员"))
                        .collect();
                }
            }
            by_file
        }
        Err(e) => return work.iter().map(|_| Outcome::failure(e, false)).collect(),
    };
    work.iter()
        .map(|w| {
            if enabled.contains(w.c.item_id.as_str()) {
                pair_match(w, &results)
            } else {
                Outcome::Review("无法排除异步重配影响")
            }
        })
        .collect()
}

fn privacy(a: &RemoteAsset, id: &str, p: &Preview) -> bool {
    !id.is_empty() && a.remote_id == id && a.owner_id == p.account_id && a.available && a.private
}

fn video_check(w: &Work, t: &mut dyn Transport, p: &Preview) -> Outcome {
    let video = &w.known[1];
    let Some(id) = &video.remote else {
        return Outcome::Review("缺少本次视频回执");
    };
    if video.created != Some(1) {
        return Outcome::Review("不能重绑已有视频");
    }
    let a = match t.asset(id) {
        Ok(a) => a,
        Err(e) => return Outcome::failure(e, false),
    };
    if !privacy(&a, id, p)
        || !a.album_ids.is_empty()
        || !a.standalone
        || a.live_video_id.is_some()
        || a.sha1 != w.c.parts[1].sha1
    {
        Outcome::Review("视频状态或可见性已变化")
    } else if !a.metadata_complete {
        Outcome::Retry("等待视频元数据处理", 1)
    } else {
        Outcome::VideoReady
    }
}

fn asset_proof(
    w: &Work,
    t: &mut dyn Transport,
    p: &Preview,
    b: &Binding,
    cancel: &impl Fn() -> bool,
) -> Outcome {
    let Some(id) = &w.known[0].remote else {
        return Outcome::Review("缺少主资产回执");
    };
    let a = match t.asset(id) {
        Ok(a) => a,
        Err(e) => return Outcome::failure(e, false),
    };
    if !privacy(&a, id, p) || !a.standalone || a.sha1 != w.c.parts[0].sha1 {
        return Outcome::Review("主资产身份、可见性或内容不符");
    }
    if !a.metadata_complete {
        return Outcome::Retry("等待元数据处理完成", 1);
    }
    if dynamic(w) {
        let Some(video_id) = a.live_video_id else {
            return Outcome::Retry("配对待确认", 1);
        };
        if video_id == *id
            || w.known
                .get(1)
                .is_some_and(|v| v.remote.as_ref() != Some(&video_id))
        {
            return Outcome::Review("配对成员与预期不符");
        }
        if t.endpoint() != &b.endpoint || cancel() {
            return Outcome::Review("已中断");
        }
        let video = match t.asset(&video_id) {
            Ok(v) => v,
            Err(e) => return Outcome::failure(e, false),
        };
        if !privacy(&video, &video_id, p)
            || video.standalone
            || !video.album_ids.is_empty()
            || !video.metadata_complete
            || w.c.parts.get(1).is_some_and(|part| part.sha1 != video.sha1)
        {
            return Outcome::Review("配对视频关系或可见性无法确认");
        }
    } else if a.live_video_id.is_some() {
        return Outcome::Review("检测到未授权的动态关系");
    }
    if cancel()
        || t.endpoint() != &b.endpoint
        || !eligible(t, w)
        || !current(t, b, p)
        || cancel()
        || p.expires_at <= now()
    {
        return Outcome::Review("账号、权限或授权已变化");
    }
    if a.album_ids.contains(&p.album.id) {
        return Outcome::Verified;
    }
    match w.step.as_str() {
        "album" => match t.add_to_album(&p.album.id, id) {
            Ok(()) => Outcome::Added,
            Err(e) => Outcome::failure(e, true),
        },
        "postcheck" | "reconciling" => Outcome::Retry("入册尚未核实，仅进行查询", 1),
        _ => Outcome::Album,
    }
}

pub(super) fn execute(
    work: &[Work],
    t: &mut dyn Transport,
    stage: Option<File>,
    p: &Preview,
    b: &Binding,
    cancel: &impl Fn() -> bool,
) -> Vec<Outcome> {
    let w = &work[0];
    if w.step == "queued" || w.step == "reconciling" && w.known[0].remote.is_none() {
        return check(work, t, b, p, cancel);
    }
    if cancel() || t.endpoint() != &b.endpoint || p.expires_at <= now() {
        return vec![Outcome::Review("已中断或授权失效")];
    }
    let result = match w.step.as_str() {
        "motion" | "upload" => {
            let Some(data) = stage else {
                return vec![Outcome::Review("上传暂存缺失")];
            };
            let n = upload_index(&w.step).unwrap();
            let video = if n == 0 && w.known.len() == 2 {
                let proof = video_check(w, t, p);
                if !matches!(proof, Outcome::VideoReady) {
                    return vec![proof];
                }
                w.known[1].remote.as_deref()
            } else {
                None
            };
            if !eligible(t, w)
                || (dynamic(w) && !current(t, b, p))
                || cancel()
                || t.endpoint() != &b.endpoint
                || p.expires_at <= now()
            {
                Outcome::Review("动态安全性或授权需重新核对")
            } else {
                match t.upload(Upload {
                    part: &w.c.parts[n],
                    data,
                    live_video_id: video,
                }) {
                    Ok(u) if !u.remote_id.is_empty() => Outcome::Uploaded(n, u),
                    Ok(_) => Outcome::Reconcile("缺少上传回执"),
                    Err(e) => Outcome::failure(e, true),
                }
            }
        }
        "verify" | "album" | "reconciling" | "postcheck" => asset_proof(w, t, p, b, cancel),
        "video_check" => video_check(w, t, p),
        _ => Outcome::Review("无法识别的发布步骤"),
    };
    vec![result]
}
