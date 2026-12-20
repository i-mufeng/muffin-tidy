//! Generated structural samples only. No photo library, network or codecs.
use std::io::Cursor;
use tidy_core::motion::{embedded_video, has_mpvd};

fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let size = ((body.len() + 8) as u32).to_be_bytes();
    [size.as_slice(), kind, body].concat()
}

fn mp4() -> Vec<u8> {
    let mut header = [0u8; 100];
    header[12..16].copy_from_slice(&1000u32.to_be_bytes());
    header[16..20].copy_from_slice(&3000u32.to_be_bytes());
    let mut tkhd = [0u8; 84];
    tkhd[76..78].copy_from_slice(&320u16.to_be_bytes());
    tkhd[80..82].copy_from_slice(&240u16.to_be_bytes());
    let handler = atom(b"hdlr", b"\0\0\0\0\0\0\0\0vide");
    let track = [atom(b"tkhd", &tkhd), atom(b"mdia", &handler)].concat();
    let movie = [atom(b"mvhd", &header), atom(b"trak", &track)].concat();
    [
        atom(b"ftyp", b"isom\0\0\0\0mp42"),
        atom(b"mdat", b"samples"),
        atom(b"moov", &movie),
    ]
    .concat()
}

fn segment(xml: &str) -> Vec<u8> {
    let data = [b"http://ns.adobe.com/xap/1.0/\0", xml.as_bytes()].concat();
    let size = ((data.len() + 2) as u16).to_be_bytes();
    [b"\xff\xe1".as_slice(), &size, &data].concat()
}

fn jpeg(xml: &str, trailer: &[u8]) -> Vec<u8> {
    [
        b"\xff\xd8".as_slice(),
        &segment(xml),
        b"\xff\xda\0\x02abc\xff\xd9",
        trailer,
    ]
    .concat()
}

fn legacy(len: usize) -> String {
    format!("<x GCamera:MicroVideo='1' GCamera:MicroVideoOffset='{len}'/>")
}

fn modern(len: usize) -> String {
    format!(
        r#"<x xmlns:cam="http://ns.google.com/photos/1.0/camera/"
        xmlns:im="http://ns.google.com/photos/1.0/container/item/" cam:MotionPhoto="1">
        <Container:Directory><rdf:Seq>
        <rdf:li><Container:Item im:Semantic="Primary" im:Mime="image/jpeg"/></rdf:li>
        <rdf:li><Container:Item im:Semantic="MotionPhoto" im:Mime="video/mp4" im:Length="{len}"/></rdf:li>
        </rdf:Seq></Container:Directory></x>"#
    )
}

fn assert_range(photo: Vec<u8>, video: &[u8]) {
    let end = photo.len() as u64;
    let mut file = Cursor::new(photo);
    file.set_position(7);
    let bounds = embedded_video(&mut file).unwrap().unwrap();
    assert_eq!(bounds, end - video.len() as u64..end);
    assert_eq!(&file.get_ref()[bounds.start as usize..], video);
    assert_eq!(file.position(), 0);
}

fn blocked(photo: Vec<u8>) {
    let mut file = Cursor::new(photo);
    assert!(embedded_video(&mut file).is_err());
    assert_eq!(file.position(), 0);
}

#[test]
fn exact_ranges_for_legacy_directory_and_ultra_hdr() {
    let video = mp4();
    for xml in [legacy(video.len()), modern(video.len())] {
        assert_range(jpeg(&xml, &video), &video);
    }
    let hdr = modern(video.len()).replace(
        "im:Semantic=\"Primary\"",
        "im:Padding='3' im:Semantic='Primary'",
    ).replace(
        "<rdf:li><Container:Item im:Semantic=\"MotionPhoto\"",
        "<rdf:li><Container:Item im:Semantic='GainMap' im:Mime='image/jpeg' im:Length='7'/></rdf:li><rdf:li><Container:Item im:Semantic=\"MotionPhoto\"",
    );
    let trailer = [b"\0\0\0\xff\xd8hdr\xff\xd9".as_slice(), &video].concat();
    assert_range(jpeg(&hdr, &trailer), &video);
    let mut unknown = trailer;
    unknown[1] = 42;
    blocked(jpeg(&hdr, &unknown));
    blocked(jpeg(&hdr, &video));
}

#[test]
fn ordinary_jpeg_has_no_range_and_disputed_offsets_never_downgrade_to_still() {
    let mut file = Cursor::new(jpeg("<x/>", b""));
    assert_eq!(embedded_video(&mut file).unwrap(), None);
    assert_eq!(file.position(), 0);
    let video = mp4();
    let len = video.len();
    for xml in [
        "<x/>".to_owned(),
        "<x GCamera:MotionPhoto='1'/>".into(),
        "<x GCamera:MotionPhoto='1' GCamera:MicroVideoOffset='18446744073709551615'/>".into(),
        legacy(len - 1),
        legacy(len + 1),
        legacy(len).replace("='1'", "='0'"),
        legacy(len).replace("<x ", "<x xmlns:GCamera='unrelated' "),
        modern(len).replace("video/mp4", "video/webm"),
        modern(len).replace("Container:Directory", "NotADirectory"),
        modern(len).replace("Primary", "Unknown"),
        modern(len).replace("</rdf:Seq>", "<rdf:li im:Semantic='Extra'/></rdf:Seq>"),
        modern(len).replace("<x ", "<x GCamera:MicroVideoOffset='1' "),
        modern(len).replace("</x>", ""),
    ] {
        blocked(jpeg(&xml, &video));
    }
    let mut ambiguous = jpeg(&legacy(len), &video);
    ambiguous.splice(2..2, segment("<x/>"));
    blocked(ambiguous);
    let mut malformed = jpeg(&legacy(len), &video);
    let tag = malformed.iter().position(|&b| b == b'<').unwrap();
    malformed[tag + 1] = 0xff;
    blocked(malformed);
    let mut bad_end = jpeg(&legacy(len), &video);
    let last = bad_end.len() - len - 1;
    bad_end[last] = 0;
    blocked(bad_end);
}

#[test]
fn ftyp_alone_duplicate_movie_broken_atoms_or_non_video_do_not_publish() {
    let video = mp4();
    let mut audio = video.clone();
    let index = audio.windows(4).position(|w| w == b"vide").unwrap();
    audio[index..index + 4].copy_from_slice(b"soun");
    let mut image = video.clone();
    image[8..12].copy_from_slice(b"heic");
    let mut empty = video.clone();
    empty[24..28].copy_from_slice(b"free");
    for bytes in [
        audio,
        image,
        empty,
        video[..20].to_vec(),
        video[..video.len() - 1].to_vec(),
        video.repeat(2),
        [video.as_slice(), b"trailer"].concat(),
        [
            video.as_slice(),
            b"\0\0\0\x01free\xff\xff\xff\xff\xff\xff\xff\xff",
        ]
        .concat(),
    ] {
        blocked(jpeg(&legacy(bytes.len()), &bytes));
    }
}

#[test]
fn heif_motion_box_is_checked_at_top_level_only() {
    let still = [atom(b"ftyp", b"heic\0\0\0\0"), atom(b"mdat", b"mpvd")].concat();
    assert!(!has_mpvd(&mut Cursor::new(&still)).unwrap());
    let mut motion = Cursor::new([still.clone(), atom(b"mpvd", &mp4())].concat());
    assert!(has_mpvd(&mut motion).unwrap());
    assert_eq!(motion.position(), 0);
    assert!(has_mpvd(&mut Cursor::new(&still[..still.len() - 1])).is_err());
}
