//! An Immich 4 upload with a camera ContentIdentifier can silently re-pair
//! unrelated remote files. Change only a proven, unique metadata UUID on the
//! anonymous publication copy. Never patch the managed file or a media payload.
use aho_corasick::AhoCorasick;
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    sync::LazyLock,
};
use uuid::Uuid;

// Reject extra linkage hints outside the supported camera metadata dialects.
// Scan chunks including their boundaries, even when the metadata follows mdat.
pub(super) fn check_markers(src: &mut File, ext: &str, identified: bool) -> Result<()> {
    static MARKERS: LazyLock<AhoCorasick> = LazyLock::new(|| {
        AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .build([
                "apple-fi:Identifier",
                "com.apple.quicktime.content.identifier",
                "MediaGroupUUID",
                "ContentIdentifier",
                "com.apple.quicktime.media-group-uuid",
                "Apple iOS\0",
            ])
            .expect("constant metadata patterns")
    });
    src.rewind()?;
    let mut seen = false;
    let mut maker = None;
    for hit in MARKERS.stream_find_iter(&mut *src) {
        let hit = hit?;
        if hit.pattern().as_usize() == 5 {
            ensure!(
                maker.replace(u64::try_from(hit.start())?).is_none(),
                "重复的 Apple MakerNote"
            );
            continue;
        }
        let known = matches!(
            (hit.pattern().as_usize(), ext),
            (0, "jpg" | "jpeg") | (1, "mov" | "mp4")
        );
        ensure!(
            known && identified && !seen,
            "发现额外或无法识别的动态配对信息"
        );
        seen = true;
    }
    if let Some(offset) = maker {
        // The intake reader intentionally treats malformed notes as missing.
        // On publication prove a missing ID is actually absent from the IFD.
        src.seek(SeekFrom::Start(offset))?;
        let mut note = Vec::new();
        (&mut *src).take(1024 * 1024).read_to_end(&mut note)?;
        let note_error = "无法核对 Apple MakerNote";
        let body = note
            .strip_prefix(b"Apple iOS\0\0\x01MM")
            .context(note_error)?;
        let count = usize::from(u16::from_be_bytes(
            body.get(..2).context(note_error)?.try_into()?,
        ));
        let table = body.get(2..2 + count * 12).context(note_error)?;
        if table.chunks_exact(12).any(|entry| entry[..2] == [0, 17]) {
            ensure!(
                identified
                    && !seen
                    && matches!(ext, "jpg" | "jpeg" | "heic" | "heif")
                    && table
                        .chunks_exact(12)
                        .filter(|entry| entry[..2] == [0, 17])
                        .count()
                        == 1
                    && tidy_core::motion::apple_identifier(&note).is_some(),
                "Apple 配对标识冲突或不完整"
            );
        }
    }
    src.rewind()?;
    Ok(())
}

fn read_back(file: &mut File, ext: &str) -> Option<String> {
    match ext {
        "mov" | "mp4" => tidy_core::quicktime::quicktime_identifier_in(file),
        "jpg" | "jpeg" | "heic" | "heif" => crate::assets::image_identifier(file),
        _ => None,
    }
}

fn canonical(s: &str) -> bool {
    Uuid::parse_str(s)
        .is_ok_and(|id| !id.is_nil() && id.hyphenated().to_string().eq_ignore_ascii_case(s))
}

pub(super) fn publication_copy(
    src: &mut File,
    dest: &mut File,
    ext: &str,
    original: &str,
    replacement: &str,
) -> Result<String> {
    ensure!(
        canonical(original)
            && canonical(replacement)
            && !original.eq_ignore_ascii_case(replacement),
        "仅支持标准 UUID 配对标识"
    );
    ensure!(dest.metadata()?.len() == 0, "发布副本必须为空");
    src.rewind()?;
    dest.rewind()?;
    let len = io::copy(src, dest)?;
    dest.rewind()?;
    let original_digest = hex::encode(tidy_core::staging::hash_reader(dest)?);
    dest.rewind()?;
    ensure!(
        read_back(dest, ext).as_deref() == Some(original),
        "原配对标识无法复核"
    );
    // A unique match plus a structured parse both before and after replacement
    // proves we changed the parsed camera field, not a coincidental byte string.
    dest.rewind()?;
    let finder = AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([original, replacement])?;
    let mut offset = None;
    for hit in finder.stream_find_iter(&mut *dest) {
        let hit = hit?;
        if offset.is_some() || hit.pattern().as_usize() != 0 {
            bail!("配对标识在文件中不唯一");
        }
        offset = Some(u64::try_from(hit.start())?);
    }
    dest.seek(SeekFrom::Start(offset.context("无法定位配对标识")?))?;
    dest.write_all(replacement.as_bytes())?;
    dest.rewind()?;
    ensure!(
        dest.metadata()?.len() == len && read_back(dest, ext).as_deref() == Some(replacement),
        "配对副本读回不符"
    );
    dest.rewind()?;
    Ok(original_digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempfile;

    const CID: &str = "01234567-89AB-4DEF-8123-456789ABCDEF";
    const NEW: &str = "9e571d46-8eb5-456a-b3f8-26550fbc9326";

    fn fixture(id: &str) -> Result<File> {
        let mut f = tempfile()?;
        let xml = format!("http://ns.adobe.com/xap/1.0/\0<rdf apple-fi:Identifier='{id}'/>");
        f.write_all(b"\xff\xd8\xff\xe1")?;
        f.write_all(&((xml.len() + 2) as u16).to_be_bytes())?;
        f.write_all(xml.as_bytes())?;
        f.write_all(b"\xff\xd9")?;
        Ok(f)
    }

    fn bytes(mut f: File) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        f.rewind()?;
        f.read_to_end(&mut buf)?;
        Ok(buf)
    }

    #[test]
    fn only_the_uuid_on_the_copy_changes() -> Result<()> {
        let mut src = fixture(CID)?;
        let mut dest = tempfile()?;
        check_markers(&mut src, "jpg", true)?;
        assert!(check_markers(&mut src, "mov", true).is_err());
        let original_digest = publication_copy(&mut src, &mut dest, "jpg", CID, NEW)?;
        assert_eq!(
            original_digest,
            tidy_fixtures::digest(&bytes(fixture(CID)?)?)
        );
        assert_eq!(dest.stream_position()?, 0);
        assert_eq!(bytes(dest)?, bytes(fixture(NEW)?)?);
        assert_eq!(bytes(src)?, bytes(fixture(CID)?)?);
        Ok(())
    }

    #[test]
    fn apple_duplicate_and_damaged_tags_are_not_plain_photos() -> Result<()> {
        let mut f = tempfile()?;
        f.write_all(b"Apple iOS\0\0\x01MM\0\0")?;
        check_markers(&mut f, "jpg", false)?;
        f.seek(SeekFrom::Start(14))?;
        f.write_all(b"\0\x02\0\x11\0\x02\0\0\0\x24\0\0\0\x28")?;
        assert!(check_markers(&mut f, "jpg", false).is_err());
        f.seek(SeekFrom::End(0))?;
        f.write_all(b"\0\x11\0\x02\0\0\0\x24\0\0\0\x28")?;
        f.write_all(CID.as_bytes())?;
        assert!(check_markers(&mut f, "jpg", true).is_err());
        assert!(check_markers(&mut f, "heic", false).is_err());
        Ok(())
    }

    #[test]
    fn reject_unproven_and_ambiguous_identifiers() -> Result<()> {
        for value in [CID.to_lowercase(), NEW.into()] {
            let mut src = fixture(CID)?;
            src.write_all(value.as_bytes())?;
            assert!(publication_copy(&mut src, &mut tempfile()?, "jpg", CID, NEW).is_err());
        }
        let mut src = fixture(CID)?;
        assert!(publication_copy(&mut src, &mut tempfile()?, "mov", CID, NEW).is_err());
        assert!(publication_copy(&mut src, &mut tempfile()?, "jpg", CID, "short").is_err());
        assert!(check_markers(&mut src, "jpg", false).is_err());
        src.seek(SeekFrom::Start(131_068))?;
        src.write_all(b"MeDiaGroupUUID")?;
        assert!(check_markers(&mut src, "jpg", true).is_err());
        Ok(())
    }
}
