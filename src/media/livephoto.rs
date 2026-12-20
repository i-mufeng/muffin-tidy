use std::fs::File;
#[cfg(test)]
use std::io::Read;
use std::path::Path;
#[cfg(test)]
use tidy_core::motion::{motion_photo_offset_in, parse_xmp, read_jpeg_xmp_from};

pub fn read_xmp_data(path: &Path) -> (bool, Option<String>) {
    File::open(path)
        .and_then(|mut file| tidy_core::motion::read_xmp_data(&mut file, tidy_core::Policy::Cli017))
        .unwrap_or_default()
}

pub(crate) use tidy_core::quicktime::{quicktime_identifier, quicktime_time, valid_companion};

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct CountingReader {
        data: Cursor<Vec<u8>>,
        bytes: usize,
    }
    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let count = self.data.read(buf)?;
            self.bytes += count;
            Ok(count)
        }
    }
    fn segment(jpeg: &mut Vec<u8>, marker: u8, payload: &[u8]) {
        jpeg.extend_from_slice(&[0xff, marker]);
        jpeg.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        jpeg.extend_from_slice(payload);
    }
    #[test]
    fn jpeg_xmp_stops_at_app1_without_reading_image_payload() {
        let xml = r#"<x:xmpmeta GCamera:MotionPhoto="1" GCamera:MicroVideoOffset="4096" apple-fi:Identifier="live-123"/>"#;
        let mut jpeg = vec![0xff, 0xd8];
        segment(&mut jpeg, 0xe0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        segment(&mut jpeg, 0xe1, b"Exif\0\0");
        let mut xmp = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
        xmp.extend_from_slice(xml.as_bytes());
        segment(&mut jpeg, 0xe1, &xmp);
        let header_len = jpeg.len();
        jpeg.extend_from_slice(&[0xff, 0xda]);
        jpeg.resize(jpeg.len() + 1024 * 1024, 0xab);
        let mut reader = CountingReader {
            data: Cursor::new(jpeg),
            bytes: 0,
        };
        let actual = read_jpeg_xmp_from(&mut reader).unwrap().unwrap();
        assert_eq!(actual, xml);
        assert_eq!(reader.bytes, header_len);
        let xmp = parse_xmp(&actual).unwrap();
        assert!(xmp.motion);
        assert_eq!(xmp.identifier.as_deref(), Some("live-123"));
        assert_eq!(xmp.legacy_offset, Some(4096));
    }

    fn embedded(xml: &str, trailer: &[u8]) -> File {
        use std::io::Write;
        let mut jpeg = vec![0xff, 0xd8];
        let mut packet = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
        packet.extend_from_slice(xml.as_bytes());
        segment(&mut jpeg, 0xe1, &packet);
        jpeg.extend_from_slice(&[0xff, 0xd9]);
        jpeg.extend_from_slice(trailer);
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(&jpeg).unwrap();
        f
    }

    #[test]
    fn validates_legacy_and_directory_motion_ranges() {
        let mp4 = b"\0\0\0\x10ftypmp42\0\0\0\0";
        let legacy = "<x GCamera:MicroVideo='1' GCamera:MicroVideoOffset = '16'/>";
        let modern = "<x Camera:MotionPhoto='1'><Container:Item Item:Length='16' Item:Mime='video/mp4' Item:Semantic='MotionPhoto'/></x>";
        for xml in [legacy, modern] {
            assert_eq!(motion_photo_offset_in(&mut embedded(xml, mp4)), Some(16));
            assert_eq!(
                motion_photo_offset_in(&mut embedded(xml, b"not-a-video-file")),
                None
            );
            assert_eq!(motion_photo_offset_in(&mut embedded(xml, &[])), None);
        }
        let invalid = "<x GCamera:MicroVideo='1' GCamera:MicroVideoOffset='18446744073709551615'/>";
        assert_eq!(motion_photo_offset_in(&mut embedded(invalid, mp4)), None);
        assert!(
            parse_xmp("<x unrelated:Identifier='backup'/>")
                .unwrap()
                .identifier
                .is_none()
        );
    }

    #[test]
    fn accepts_vendor_motion_markers_without_matching_suffixes() {
        for key in [
            "Camera:MotionPhoto",
            "GCamera:MotionPhoto",
            "GCamera:MicroVideo",
            "Camera:MicroVideo",
            "MicroVideo:MicroVideo",
        ] {
            assert!(parse_xmp(&format!("<item {key}='1'/>")).unwrap().motion);
            assert!(!parse_xmp(&format!("<item {key}='0'/>")).unwrap().motion);
            assert!(
                !parse_xmp(&format!("<item Missing{key}='1'/>"))
                    .unwrap()
                    .motion
            );
        }
    }
    #[test]
    fn jpeg_without_xmp_stops_before_entropy_data() {
        let mut reader = CountingReader {
            data: Cursor::new(vec![0xff, 0xd8, 0xff, 0xda, 0, 2, 1, 2, 3]),
            bytes: 0,
        };
        assert!(read_jpeg_xmp_from(&mut reader).unwrap().is_none());
        assert_eq!(reader.bytes, 4);
    }
    #[test]
    fn corrupt_segments_and_truncated_headers_are_safe() {
        for bytes in [
            vec![],
            vec![0xff],
            vec![0xff, 0xd8, 0xff, 0xe1, 0, 0],
            vec![0xff, 0xd8, 0xff, 0xe1, 0, 1],
            vec![0xff, 0xd8, 0xff, 0xe1, 0, 99],
            vec![0xff, 0xd8, 0xff, 0xff],
            vec![0xff, 0xd8, 0xff, 0xd9],
        ] {
            assert!(read_jpeg_xmp_from(Cursor::new(bytes)).unwrap().is_none());
        }
    }
    #[test]
    fn malformed_header_cannot_exceed_read_budget() {
        let mut jpeg = vec![0xff, 0xd8];
        for _ in 0..20 {
            segment(&mut jpeg, 0xe2, &vec![0; 60_000]);
        }
        let mut reader = CountingReader {
            data: Cursor::new(jpeg),
            bytes: 0,
        };
        assert!(read_jpeg_xmp_from(&mut reader).unwrap().is_none());
        assert!(reader.bytes <= 512 * 1024);
    }
}
