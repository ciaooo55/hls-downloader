use super::*;

#[test]
fn redirected_mpd_resolves_base_and_template_at_final_document() {
    use crate::http_engine::serve_redirect_test_responses;
    let xml = r#"<MPD mediaPresentationDuration="PT2S"><BaseURL>media/</BaseURL><Period><Representation id="v" mimeType="video/mp4"><SegmentTemplate duration="2" initialization="init.mp4" media="$Number$.m4s"/></Representation></Period></MPD>"#;
    let (origin, server) = serve_redirect_test_responses(vec![
        "HTTP/1.1 307 Redirect\r\nLocation: /new/path/live.mpd\r\nContent-Length: 0\r\n\r\n".into(),
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{xml}",
            xml.len()
        ),
    ]);
    let (mpd, _) = load_mpd(&format!("{origin}/entry"), &HashMap::new(), "").unwrap();
    let rep = &mpd.representations[0];
    assert_eq!(rep.base_url, format!("{origin}/new/path/media/"));
    assert_eq!(
        rep.init.as_ref().unwrap(),
        &format!("{origin}/new/path/media/init.mp4")
    );
    assert_eq!(rep.media, [format!("{origin}/new/path/media/1.m4s")]);
    assert!(server.join().unwrap()[1].starts_with("GET /new/path/live.mpd "));
}

#[test]
fn public_mpd_rejects_private_base_and_segment_urls() {
    for contents in [
        "<BaseURL>http://[fc00::1]/</BaseURL>",
        r#"<SegmentList><SegmentURL media="//10.0.0.1/video"/></SegmentList>"#,
    ] {
        let xml =
            format!("<MPD><Period><Representation>{contents}</Representation></Period></MPD>");
        assert!(parse_mpd(&xml, "https://cdn.example/video.mpd")
            .unwrap_err()
            .contains("private network"));
    }
}

#[test]
fn mpd_xml_namespaces_comments_and_signed_urls_keep_the_same_tracks() {
    let plain = r#"<MPD mediaPresentationDuration="PT4S"><Period><AdaptationSet mimeType="video/mp4">
<BaseURL>https://cdn.test/video/</BaseURL><SegmentTemplate initialization="init.mp4?key=a&amp;sig=b" media="$Number$.m4s?key=a&amp;sig=b" duration="2"/>
<Representation id="v" bandwidth="1000" height="720"/>
</AdaptationSet><AdaptationSet mimeType="audio/mp4" lang="zh"><Representation id="a"><BaseURL>audio.mp4</BaseURL></Representation></AdaptationSet></Period></MPD>"#;
    let namespaced = plain.replace('<', "<d:").replace("<d:/", "</d:").replacen(
        "<d:MPD ",
        "<d:MPD xmlns:d=\"urn:mpeg:dash:schema:mpd:2011\" ",
        1,
    );
    let namespaced = format!(
        "<?xml version=\"1.0\"?><!-- <Period><Representation id=\"fake\"/> -->{namespaced}"
    );
    let expected = parse_mpd(plain, "https://origin.test/manifest.mpd").unwrap();
    assert_eq!(
        parse_mpd(&namespaced, "https://origin.test/manifest.mpd").unwrap(),
        expected
    );
    assert_eq!(
        expected.representations[0].media,
        [
            "https://cdn.test/video/1.m4s?key=a&sig=b",
            "https://cdn.test/video/2.m4s?key=a&sig=b",
        ]
    );
    assert_eq!(expected.representations[1].lang, "zh");
    for xml in [
        format!("<html>{plain}</html>"),
        format!("<!-- {plain} -->"),
        plain.replace("</MPD>", ""),
    ] {
        assert!(parse_mpd(&xml, "https://origin.test/manifest.mpd").is_err());
    }
}

#[test]
fn core_completion_dash_inherits_bases_lists_and_decodes_signed_urls() {
    let xml = r#"<MPD><BaseURL serviceLocation="primary">https://cdn.test/media/</BaseURL><Period>
<BaseURL>episode/</BaseURL><AdaptationSet mimeType="video/mp4"><BaseURL>video/</BaseURL>
<SegmentList duration="4"><Initialization sourceURL="init.mp4?part=0&amp;sig=abc"/><SegmentURL media="first.m4s?part=1&#38;sig=abc"/></SegmentList>
<Representation id="one"><BaseURL>low/</BaseURL></Representation>
<Representation id="two"><BaseURL><![CDATA[high/]]></BaseURL></Representation>
<Representation id="own"><SegmentTemplate initialization="own-init.mp4" media="own-$Number$.m4s"><SegmentTimeline><S d="2" r="1"/></SegmentTimeline></SegmentTemplate></Representation>
</AdaptationSet><AdaptationSet mimeType="audio/mp4"><Representation id="audio"><BaseURL>audio.mp4?part=0&amp;sig=abc</BaseURL></Representation></AdaptationSet>
</Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://origin.test/manifest.mpd").unwrap();
    for (representation, directory) in parsed.representations.iter().take(2).zip(["low", "high"]) {
        let base = format!("https://cdn.test/media/episode/video/{directory}/");
        assert_eq!(representation.base_url, base);
        assert_eq!(
            representation.init.as_deref(),
            Some(format!("{base}init.mp4?part=0&sig=abc").as_str())
        );
        assert_eq!(
            representation.media,
            [format!("{base}first.m4s?part=1&sig=abc")]
        );
        assert_eq!(representation.media_durations, [4.0]);
    }
    assert_eq!(
        parsed.representations[2].media,
        [
            "https://cdn.test/media/episode/video/own-1.m4s",
            "https://cdn.test/media/episode/video/own-2.m4s"
        ]
    );
    assert_eq!(
        parsed.representations[2].init.as_deref(),
        Some("https://cdn.test/media/episode/video/own-init.mp4")
    );
    assert_eq!(
        parsed.representations[3].base_url,
        "https://cdn.test/media/episode/audio.mp4?part=0&sig=abc"
    );
    assert!(parsed.representations[3].media.is_empty());

    let xml = r#"<MPD><Period><AdaptationSet mimeType="video/mp4">
<SegmentTemplate initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/$Number$-$Time$.m4s" timescale="100" startNumber="1"><SegmentTimeline><S t="100" d="100" r="1"/></SegmentTimeline></SegmentTemplate>
<Representation id="own"><SegmentTemplate timescale="10" startNumber="9"><SegmentTimeline><S t="20" d="20" r="1"/></SegmentTimeline></SegmentTemplate></Representation>
<Representation id="inherited"><SegmentTemplate startNumber="4"/></Representation>
</AdaptationSet></Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/manifest.mpd").unwrap();
    assert_eq!(
        parsed.representations[0].media,
        [
            "https://cdn.test/own/9-20.m4s",
            "https://cdn.test/own/10-40.m4s"
        ]
    );
    assert_eq!(parsed.representations[0].media_durations, [2.0, 2.0]);
    assert_eq!(
        parsed.representations[0].init.as_deref(),
        Some("https://cdn.test/own/init.mp4")
    );
    assert_eq!(
        parsed.representations[1].media,
        [
            "https://cdn.test/inherited/4-100.m4s",
            "https://cdn.test/inherited/5-200.m4s"
        ]
    );
    assert_eq!(parsed.representations[1].media_durations, [1.0, 1.0]);
}

#[test]
fn dynamic_timeline_uses_explicit_period_end_without_rounding_extra_segment() {
    let xml = r#"<MPD type = 'dynamic'><Period duration='PT0.07S'><Representation id='v'><SegmentTemplate timescale='100' media='$Time$.m4s'><SegmentTimeline><S t='0' d='1' r='-1'/></SegmentTimeline></SegmentTemplate></Representation></Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/list.mpd").unwrap();
    assert!(parsed.dynamic);
    assert_eq!(
        parsed.representations[0].media,
        (0..7)
            .map(|n| format!("https://cdn.test/{n}.m4s"))
            .collect::<Vec<_>>()
    );
    assert_eq!(ceil_segment_units(0.07 * 100.0), 7.0);
    assert_eq!(ceil_segment_units(7.1), 8.0);
}

#[test]
fn negative_timeline_repeat_uses_next_time_or_period_end() {
    for (timeline, offset) in [
        ("<S t=\"0\" d=\"4\" r=\"-1\"/><S\n t=\"12\" d=\"4\"/>", 0),
        ("<S t=\"8\" d=\"4\" r=\"-1\"/>", 8),
    ] {
        let xml = format!(
            r#"<MPD type="static"><Period duration="PT16S"><AdaptationSet><Representation id="v"><SegmentTemplate timescale="1" presentationTimeOffset="{offset}" media="$Time$.m4s"><SegmentTimeline>{timeline}</SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#
        );
        let parsed = parse_mpd(&xml, "https://cdn.test/list.mpd").unwrap();
        assert_eq!(
            parsed.representations[0].media,
            (0..4)
                .map(|n| format!("https://cdn.test/{}.m4s", offset + n * 4))
                .collect::<Vec<_>>()
        );
        assert_eq!(parsed.representations[0].media_durations, vec![4.0; 4]);
    }
    let xml = r#"<MPD><Period><Representation id="v"><SegmentTemplate media="$Time$.m4s"><SegmentTimeline><S d="4" r="-1"/></SegmentTimeline></SegmentTemplate></Representation></Period></MPD>"#;
    assert!(parse_mpd(xml, "https://cdn.test/list.mpd")
        .unwrap_err()
        .contains("unbounded"));
}

#[test]
fn byte_range_segment_lists_are_not_treated_as_whole_files() {
    let xml = r#"<MPD><Period><Representation id="v"><BaseURL>all.mp4?token=signed</BaseURL><SegmentList duration="2"><Initialization range="0-99"/><SegmentURL mediaRange="100-199"/><SegmentURL media="all.mp4?token=signed" mediaRange="200-299"/></SegmentList></Representation></Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/list.mpd").unwrap();
    let track = &parsed.representations[0];
    assert_eq!(
        track.init.as_deref(),
        Some("https://cdn.test/all.mp4?token=signed")
    );
    assert_eq!(
        track.init_range,
        Some(ByteRange {
            start: 0,
            length: 100
        })
    );
    assert_eq!(track.media, vec![track.init.clone().unwrap(); 2]);
    assert_eq!(
        track.media_ranges,
        vec![
            Some(ByteRange {
                start: 100,
                length: 100
            }),
            Some(ByteRange {
                start: 200,
                length: 100
            })
        ]
    );
    assert_eq!(track.media_durations, vec![2.0, 2.0]);
    for value in [
        "",
        "99-0",
        "0-18446744073709551615",
        "18446744073709551616-18446744073709551617",
        "0-",
        "-1",
        "+0-99",
        "0-99-100",
    ] {
        for (element, field) in [("Initialization", "range"), ("SegmentURL", "mediaRange")] {
            let xml = format!("<MPD><Period><Representation><SegmentList><{element} {field}=\"{value}\"/></SegmentList></Representation></Period></MPD>");
            assert!(
                parse_mpd(&xml, "https://cdn.test/list.mpd")
                    .unwrap_err()
                    .contains("byte range"),
                "{xml}"
            );
        }
    }
}

fn serve_dash_files(
    files: HashMap<String, Vec<u8>>,
    requests: usize,
) -> (String, std::thread::JoinHandle<Vec<String>>) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let worker = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for _ in 0..requests {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut request = String::new();
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                request.push_str(&line);
            }
            let path = request
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            let body = files
                .get(path)
                .unwrap_or_else(|| panic!("unexpected request: {request}"));
            let range = request.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("Range").then_some(value.trim())
            });
            if let Some(range) = range {
                let (start, end) = range
                    .strip_prefix("bytes=")
                    .unwrap()
                    .split_once('-')
                    .unwrap();
                let start = start.parse::<usize>().unwrap();
                let end = end.parse::<usize>().unwrap();
                let bytes = &body[start..=end];
                write!(socket, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len(), bytes.len()).unwrap();
                socket.write_all(bytes).unwrap();
            } else {
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                socket.write_all(body).unwrap();
            }
            seen.push(request);
        }
        seen
    });
    (url, worker)
}

fn serve_byte_ranges(
    body: Vec<u8>,
    requests: usize,
) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let (base, worker) = serve_dash_files(
        HashMap::from([("/all.mp4?token=signed".into(), body)]),
        requests,
    );
    (format!("{base}/all.mp4?token=signed"), worker)
}

fn sidx_fixture(version: u8, first_offset: u64, wide_box: bool, entries: &[(u32, u32)]) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&(u32::from(version) << 24).to_be_bytes());
    payload.extend_from_slice(&1u32.to_be_bytes());
    payload.extend_from_slice(&1000u32.to_be_bytes());
    if version == 0 {
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&(first_offset as u32).to_be_bytes());
    } else {
        payload.extend_from_slice(&0x1_0000_0020u64.to_be_bytes());
        payload.extend_from_slice(&first_offset.to_be_bytes());
    }
    payload.extend_from_slice(&0u16.to_be_bytes());
    payload.extend_from_slice(&(entries.len() as u16).to_be_bytes());
    for (size, duration) in entries {
        payload.extend_from_slice(&size.to_be_bytes());
        payload.extend_from_slice(&duration.to_be_bytes());
        payload.extend_from_slice(&0x9000_0000u32.to_be_bytes());
    }
    let mut bytes = Vec::new();
    if wide_box {
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(b"sidx");
        bytes.extend_from_slice(&(payload.len() as u64 + 16).to_be_bytes());
    } else {
        bytes.extend_from_slice(&(payload.len() as u32 + 8).to_be_bytes());
        bytes.extend_from_slice(b"sidx");
    }
    bytes.extend(payload);
    bytes
}

#[test]
fn sidx_versions_and_box_sizes_use_the_box_end_as_the_offset_anchor() {
    for version in [0, 1] {
        for wide in [false, true] {
            let offset = if version == 0 { 16 } else { 0x1_0000_0010 };
            let sidx = sidx_fixture(version, offset, wide, &[(20, 1000), (30, 1500)]);
            let free = [0, 0, 0, 8, b'f', b'r', b'e', b'e'];
            let bytes = [free.as_slice(), &sidx, &free].concat();
            let start = 100 + free.len() as u64 + sidx.len() as u64 + offset;
            assert_eq!(
                parse_sidx(&bytes, 100).unwrap(),
                vec![
                    (ByteRange { start, length: 20 }, 1.0),
                    (
                        ByteRange {
                            start: start + 20,
                            length: 30
                        },
                        1.5
                    ),
                ]
            );
        }
    }
}

#[test]
fn sidx_rejects_malformed_nested_and_overflowing_indices() {
    let good = sidx_fixture(0, 0, false, &[(20, 1000)]);
    for end in 0..good.len() {
        assert!(parse_sidx(&good[..end], 0).is_err(), "prefix {end}");
    }
    for (offset, value) in [
        (0, 0),
        (0, 4),
        (8, 2 << 24),
        (8, 1),
        (16, 0),
        (28, 0),
        (28, 2),
        (32, 0),
        (36, 0),
        (32, 0x8000_0014),
    ] {
        let mut bad = good.clone();
        bad[offset..offset + 4].copy_from_slice(&u32::to_be_bytes(value));
        assert!(parse_sidx(&bad, 0).is_err(), "field {offset}={value}");
    }
    assert!(
        parse_sidx(&sidx_fixture(1, u64::MAX, false, &[(20, 1000)]), 1)
            .unwrap_err()
            .contains("overflow")
    );
    assert!(parse_sidx(&good, u64::MAX - good.len() as u64 - 10)
        .unwrap_err()
        .contains("overflow"));
    let mut oversized = vec![0; MAX_SIDX_BYTES as usize + 1];
    oversized[..good.len()].copy_from_slice(&good);
    assert!(parse_sidx(&oversized, 0).unwrap_err().contains("limit"));
}

#[test]
fn segment_base_inherits_overrides_and_respects_nearer_addressing_types() {
    let xml = r#"<MPD><Period><SegmentBase indexRange="100-199"><Initialization range="0-99"/></SegmentBase><AdaptationSet mimeType="video/mp4"><BaseURL>https://cdn.test/</BaseURL>
<Representation id="inherit"><BaseURL>in.mp4?sig=a&amp;b=c</BaseURL><SegmentBase/></Representation>
<Representation id="override"><BaseURL>out.mp4</BaseURL><SegmentBase indexRange="200-299"><Initialization sourceURL="init.mp4" range="10-49"/></SegmentBase></Representation>
<Representation id="list"><SegmentList><SegmentURL media="seg.m4s"/></SegmentList></Representation>
<Representation id="template"><SegmentTemplate media="$Number$.m4s"><SegmentTimeline><S d="2"/></SegmentTimeline></SegmentTemplate></Representation>
</AdaptationSet></Period></MPD>"#;
    let tracks = parse_mpd(xml, "https://origin.test/mpd")
        .unwrap()
        .representations;
    assert_eq!(
        tracks[0].index_range,
        Some(ByteRange {
            start: 100,
            length: 100
        })
    );
    assert_eq!(
        tracks[0].init.as_deref(),
        Some("https://cdn.test/in.mp4?sig=a&b=c")
    );
    assert_eq!(
        tracks[0].init_range,
        Some(ByteRange {
            start: 0,
            length: 100
        })
    );
    assert_eq!(
        tracks[1].index_range,
        Some(ByteRange {
            start: 200,
            length: 100
        })
    );
    assert_eq!(tracks[1].init.as_deref(), Some("https://cdn.test/init.mp4"));
    assert_eq!(
        tracks[1].init_range,
        Some(ByteRange {
            start: 10,
            length: 40
        })
    );
    assert_eq!(tracks[2].index_range, None);
    assert_eq!(tracks[2].media, vec!["https://cdn.test/seg.m4s"]);
    assert_eq!(tracks[3].index_range, None);
    assert_eq!(tracks[3].media, vec!["https://cdn.test/1.m4s"]);
    for ancestor in [
        "<SegmentList><Initialization sourceURL=\"wrong.mp4\"/></SegmentList>",
        "<SegmentTemplate initialization=\"wrong.mp4\"/>",
    ] {
        let xml = format!(
            r#"<MPD><Period>{ancestor}<Representation><SegmentBase indexRange="50-99"><Initialization range="0-49"/></SegmentBase></Representation></Period></MPD>"#
        );
        let track = parse_mpd(&xml, "https://cdn.test/all.mp4")
            .unwrap()
            .representations
            .remove(0);
        assert!(track.media.is_empty());
        assert_eq!(track.init.as_deref(), Some("https://cdn.test/all.mp4"));
        assert_eq!(
            track.index_range,
            Some(ByteRange {
                start: 50,
                length: 50
            })
        );
    }
    for base in ["<SegmentBase><RepresentationIndex sourceURL=\"other.idx\"/></SegmentBase>", "<SegmentBase indexRange=\"1-10\"><RepresentationIndex sourceURL=\"other.idx\"/></SegmentBase>"] {
        let xml = format!("<MPD><Period><Representation>{base}</Representation></Period></MPD>");
        assert!(parse_mpd(&xml, "https://cdn.test/all.mp4").unwrap_err().contains("unsupported"));
    }
}

#[test]
fn segment_base_without_index_range_is_one_whole_file_segment() {
    let xml = r#"<MPD type="static" mediaPresentationDuration="PT6.5S"><Period><BaseURL>https://cdn.test/v/</BaseURL>
<Representation id="bare" mimeType="video/mp4"><BaseURL>bare.mp4?sig=1</BaseURL><SegmentBase/></Representation>
<Representation id="same" mimeType="video/mp4"><BaseURL>same.mp4</BaseURL><SegmentBase><Initialization sourceURL="https://CDN.test:443/v/same.mp4" range="0-99"/></SegmentBase></Representation>
<Representation id="split" mimeType="video/mp4"><BaseURL>body.mp4</BaseURL><SegmentBase timescale="1000"><Initialization sourceURL="head.mp4" range="0-49"/></SegmentBase></Representation>
</Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/manifest.mpd").unwrap();
    let [bare, same, split] = &parsed.representations[..] else {
        panic!("three representations")
    };
    assert!(bare.whole_file && same.whole_file && split.whole_file);
    assert_eq!(bare.media, ["https://cdn.test/v/bare.mp4?sig=1"]);
    assert_eq!(bare.media_ranges, [None]);
    assert_eq!(bare.media_durations, [6.5]);
    assert_eq!(bare.init, None);
    // The ranged init lives inside the whole file, so it is not fetched twice.
    assert_eq!(
        (same.media.len(), same.init.clone(), same.init_range),
        (1, None, None)
    );
    assert_eq!(split.init.as_deref(), Some("https://cdn.test/v/head.mp4"));
    assert_eq!(
        split.init_range,
        Some(ByteRange {
            start: 0,
            length: 50
        })
    );
    assert_eq!(split.media, ["https://cdn.test/v/body.mp4"]);
    // expand_segment_base leaves a whole-file track untouched (no index fetch).
    let mut track = bare.clone();
    expand_segment_base(
        &mut track,
        &HashMap::new(),
        "",
        Path::new("/nonexistent-control"),
    )
    .unwrap();
    assert_eq!(&track, bare);
    // Whole-file tracks embed their own moov; stitching periods of them is refused.
    let two = r#"<MPD type="static"><Period duration="PT1S"><Representation id="v" mimeType="video/mp4"><BaseURL>a.mp4</BaseURL><SegmentBase/></Representation></Period><Period duration="PT1S"><Representation id="v" mimeType="video/mp4"><BaseURL>b.mp4</BaseURL><SegmentBase/></Representation></Period></MPD>"#;
    let parsed = parse_mpd(two, "https://cdn.test/m.mpd").unwrap();
    assert!(
        concat_period_parts(period_parts(&parsed, &parsed.representations[0], "").unwrap())
            .unwrap_err()
            .contains("SegmentBase")
    );
}

#[test]
fn whole_file_segment_base_downloads_whole_resource() {
    let body = b"ftypmoovmdat-whole-file".to_vec();
    let (base, server) = serve_dash_files(HashMap::from([("/all.mp4".into(), body.clone())]), 1);
    let xml = r#"<MPD><Period duration="PT2S"><Representation id="v" mimeType="video/mp4"><SegmentBase/></Representation></Period></MPD>"#;
    let track = parse_mpd(xml, &format!("{base}/all.mp4"))
        .unwrap()
        .representations
        .remove(0);
    let root = std::env::temp_dir().join(format!("hls-dash-whole-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let (files, _) = download_dash_primary(
        &track,
        true,
        &root,
        &HashMap::new(),
        "",
        &control,
        &mut DashCheckpoint::load(&root),
        None,
        1,
        1,
    )
    .unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(fs::read(&files[0]).unwrap(), body);
    let request = server.join().unwrap().remove(0).to_ascii_lowercase();
    assert!(
        !request.contains("range:"),
        "whole resource must not be ranged"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn whole_file_segment_base_resumes_legacy_checkpoint() {
    let body = b"ftypmoovmdat-whole-file".to_vec();
    let (base, server) = serve_dash_files(HashMap::from([("/all.mp4".into(), body.clone())]), 1);
    let url = format!("{base}/all.mp4");
    let init = url.replacen("http://", "HTTP://", 1);
    let xml = format!(
        r#"<MPD><Period duration="PT2S"><Representation id="v" mimeType="video/mp4"><SegmentBase><Initialization sourceURL="{init}" range="0-3"/></SegmentBase></Representation></Period></MPD>"#
    );
    let track = parse_mpd(&xml, &url).unwrap().representations.remove(0);
    let root = std::env::temp_dir().join(format!("hls-dash-legacy-whole-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let previous_file = root.join("seg-0001.m4s");
    let cached = b"ftypmoovmdat-cached-file";
    fs::write(&previous_file, cached).unwrap();
    fs::write(root.join("init.mp4"), b"ftyp").unwrap();
    let identity = dash_file_identity("video", "1", "v", &url, None, "video/mp4");
    let mut checkpoint = DashCheckpoint::load(&root);
    checkpoint.remember("seg-0001.m4s", &identity, cached.len() as u64);
    checkpoint.save(&root).unwrap();

    let download = || {
        download_dash_primary(
            &track,
            true,
            &root,
            &HashMap::new(),
            "",
            &control,
            &mut DashCheckpoint::load(&root),
            None,
            1,
            1,
        )
        .unwrap()
        .0
    };
    let restored = download();
    let restored_bytes = fs::read(&restored[0]).unwrap();
    let expected = std::slice::from_ref(&previous_file);
    if restored.as_slice() != expected {
        fs::remove_dir_all(&root).unwrap();
    }
    assert_eq!(restored.as_slice(), expected);
    assert_eq!(restored_bytes, cached);

    fs::write(&previous_file, b"truncated").unwrap();
    let replaced = download();
    let replaced_bytes = fs::read(&replaced[0]).unwrap();
    fs::write(&previous_file, cached).unwrap();
    let resumed = download();
    fs::remove_dir_all(root).unwrap();
    assert_eq!(replaced[0].file_name().unwrap(), "seg-0000.m4s");
    assert_eq!(replaced_bytes, body);
    assert_eq!(resumed, replaced);
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn multi_period_primary_writes_period_maps_into_local_playlists() {
    let files = HashMap::from([
        ("/p1/init.mp4".to_string(), b"I1".to_vec()),
        ("/p1/1.m4s".to_string(), b"A1".to_vec()),
        ("/p2/init.mp4".to_string(), b"I2".to_vec()),
        ("/p2/1.m4s".to_string(), b"B1".to_vec()),
        ("/p2/2.m4s".to_string(), b"B2".to_vec()),
    ]);
    let (base, server) = serve_dash_files(files, 5);
    let xml = r#"<MPD type="static"><Period duration="PT2S"><BaseURL>p1/</BaseURL><Representation id="v" mimeType="video/mp4"><SegmentTemplate duration="2" initialization="init.mp4" media="$Number$.m4s"/></Representation></Period><Period duration="PT2S"><BaseURL>p2/</BaseURL><Representation id="v" mimeType="video/mp4"><SegmentList duration="1"><Initialization sourceURL="init.mp4"/><SegmentURL media="1.m4s"/><SegmentURL media="2.m4s"/></SegmentList></Representation></Period></MPD>"#;
    let parsed = parse_mpd(xml, &format!("{base}/manifest.mpd")).unwrap();
    let track = concat_period_parts(period_parts(&parsed, &parsed.representations[0], "").unwrap())
        .unwrap();
    let root = std::env::temp_dir().join(format!("hls-dash-periods-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let (files, _) = download_dash_primary(
        &track,
        true,
        &root,
        &HashMap::new(),
        "",
        &control,
        &mut DashCheckpoint::load(&root),
        None,
        5,
        4,
    )
    .unwrap();
    assert_eq!(
        files
            .iter()
            .flat_map(|path| fs::read(path).unwrap())
            .collect::<Vec<_>>(),
        b"I1A1I2B1B2"
    );
    write_dash_playlist(&root, &files).unwrap();
    let local = fs::read_to_string(root.join("local.m3u8")).unwrap();
    assert!(local.contains("#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4.000,\nseg-0001.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"seg-0002-init.mp4\"\n#EXTINF:4.000,\nseg-0003.m4s\n#EXTINF:4.000,\nseg-0004.m4s\n"), "{local}");
    let preview = fs::read_to_string(root.join("preview-video.m3u8")).unwrap();
    assert!(preview.contains("#EXTINF:2.000000,\nseg-0001.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"seg-0002-init.mp4\"\n#EXTINF:1.000000,\nseg-0003.m4s"), "{preview}");
    assert_eq!(server.join().unwrap().len(), 5);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn real_multi_period_av_download_merges_through_ffmpeg() {
    let ffmpeg = crate::media::merge::locate_ffmpeg().expect("configure HLS_FFMPEG");
    for shared_init in [false, true] {
        let root =
            std::env::temp_dir().join(format!("hls-dash-real-periods-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut files = HashMap::new();
        let mut periods = Vec::new();
        let mut requests = 1;
        for (period, tone) in [("p1", 440), ("p2", 880)] {
            let dir = root.join("src").join(period);
            fs::create_dir_all(&dir).unwrap();
            let status = Command::new(&ffmpeg)
                .current_dir(&dir)
                .args([
                    "-v",
                    "error",
                    "-nostdin",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=size=160x120:rate=25:duration=2",
                    "-f",
                    "lavfi",
                    "-i",
                ])
                .arg(format!(
                    "sine=frequency={tone}:sample_rate=48000:duration=2"
                ))
                .args([
                    "-map",
                    "0:v",
                    "-map",
                    "1:a",
                    "-c:v",
                    "libx264",
                    "-g",
                    "25",
                    "-pix_fmt",
                    "yuv420p",
                    "-c:a",
                    "aac",
                    "-f",
                    "dash",
                    "-seg_duration",
                    "1",
                    "-use_template",
                    "1",
                    "-use_timeline",
                    "1",
                    "-init_seg_name",
                    "init-$RepresentationID$.m4s",
                    "-media_seg_name",
                    "chunk-$RepresentationID$-$Number%05d$.m4s",
                    "out.mpd",
                ])
                .status()
                .unwrap();
            if !status.success() {
                eprintln!("skipped: FFmpeg cannot build the fixture (libx264/aac missing?)");
                let _ = fs::remove_dir_all(&root);
                return;
            }
            let mut sets = String::new();
            for (id, kind) in [("0", "video"), ("1", "audio")] {
                let mut segments: Vec<_> = fs::read_dir(&dir)
                    .unwrap()
                    .filter_map(|entry| {
                        let name = entry.unwrap().file_name().into_string().unwrap();
                        name.starts_with(&format!("chunk-{id}-")).then_some(name)
                    })
                    .collect();
                segments.sort();
                for name in segments.iter().chain([&format!("init-{id}.m4s")]) {
                    let bytes = fs::read(dir.join(name)).unwrap();
                    if shared_init && name.starts_with("init-") {
                        let key = format!("/{name}");
                        if let Some(first) = files.get(&key) {
                            assert_eq!(first, &bytes, "shared initialization must be identical");
                        } else {
                            files.insert(key, bytes);
                            requests += 1;
                        }
                    } else {
                        files.insert(format!("/{period}/{name}"), bytes);
                        requests += 1;
                    }
                }
                let list: String = segments
                    .iter()
                    .map(|name| format!(r#"<SegmentURL media="{name}"/>"#))
                    .collect();
                let init_prefix = if shared_init { "/" } else { "" };
                sets.push_str(&format!(r#"<AdaptationSet contentType="{kind}" mimeType="{kind}/mp4"><Representation id="{period}-{kind}" bandwidth="1000"><SegmentList><Initialization sourceURL="{init_prefix}init-{id}.m4s"/>{list}</SegmentList></Representation></AdaptationSet>"#));
            }
            let start = if period == "p1" { 0 } else { 2 };
            periods.push(format!(
                r#"<Period id="{period}" start="PT{start}S" duration="PT2S"><BaseURL>{period}/</BaseURL>{sets}</Period>"#
            ));
        }
        files.insert(
            "/manifest.mpd".into(),
            format!(
                r#"<MPD type="static" mediaPresentationDuration="PT4S">{}</MPD>"#,
                periods.concat()
            )
            .into_bytes(),
        );
        let (base, server) = serve_dash_files(files.clone(), requests);
        let task = root.join("task");
        let control = root.join("control");
        fs::write(&control, "run").unwrap();
        let output = download_dash_selected(
            &format!("{base}/manifest.mpd"),
            &HashMap::new(),
            "",
            &task,
            &control,
            0,
            0,
            "",
            false,
            "",
            4,
            0,
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), requests);
        let decode = |output: &Path| {
            let frames = Command::new(&ffmpeg)
                .args(["-v", "error", "-nostdin", "-i"])
                .arg(output)
                .args(["-f", "framecrc", "-"])
                .output()
                .unwrap();
            assert!(
                frames.status.success(),
                "{}",
                String::from_utf8_lossy(&frames.stderr)
            );
            String::from_utf8(frames.stdout).unwrap()
        };
        let text = decode(&output);
        let video = text.lines().filter(|line| line.starts_with("0,")).count();
        let audio = text.lines().filter(|line| line.starts_with("1,")).count();
        assert_eq!(video, 100, "both Periods' video frames survive the merge");
        assert!(
            audio >= 180,
            "both Periods' audio survive the merge: {audio}"
        );
        // Keep the media URLs identical across Periods to catch URL-only
        // deduplication. Initialization URLs still cover both variants.
        let periods: Vec<_> = periods
            .iter()
            .map(|period| period.replace(r#"media="chunk-"#, r#"media="/reused-chunk-"#))
            .collect();
        let manifest_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits = manifest_hits.clone();
        let origin = super::super::harness::serve_dynamic(std::sync::Arc::new(move |path, hit| {
            if path == "/manifest.mpd" {
                hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let (kind, periods) = match hit {
                    1 => ("dynamic", periods[0].clone()),
                    2 if shared_init => ("dynamic", periods[1].clone()), // no overlap
                    2 => ("dynamic", periods.concat()),
                    3 => ("dynamic", periods[1].clone()),
                    4 => ("dynamic", periods[0].clone()), // stale cache after the rollover
                    _ => ("static", periods[1].clone()),
                };
                return Some(
                    format!(r#"<MPD type="{kind}" minimumUpdatePeriod="PT0.4S">{periods}</MPD>"#)
                        .into_bytes(),
                );
            }
            if let Some(name) = path.strip_prefix("/reused-") {
                assert!(hit <= 2, "duplicate segment requested: {path}");
                let period = if hit == 1 { "p1" } else { "p2" };
                return files.get(&format!("/{period}/{name}")).cloned();
            }
            files.get(path).cloned()
        }));
        let live_task = root.join("live");
        let live_output = download_dash_selected(
            &format!("{}/manifest.mpd", origin.base),
            &HashMap::new(),
            "",
            &live_task,
            &control,
            0,
            0,
            "",
            false,
            "",
            4,
            0,
        )
        .unwrap();
        assert_eq!(manifest_hits.load(std::sync::atomic::Ordering::Relaxed), 5);
        let live_frames = decode(&live_output);
        assert_eq!(live_frames.lines().count(), text.lines().count());
        for (live, vod) in live_frames.lines().zip(text.lines()) {
            assert_eq!(live, vod, "live and VOD decoded timestamps and checksums");
        }
        for playlist in ["local.m3u8", "audio/local.m3u8"] {
            let listed = fs::read_to_string(live_task.join(playlist)).unwrap();
            assert_eq!(listed.matches("#EXT-X-DISCONTINUITY").count(), 1);
            assert_eq!(
                listed.matches("#EXT-X-MAP:").count(),
                if shared_init { 1 } else { 2 }
            );
        }
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn segment_base_downloads_with_credentials_and_reuses_checked_media() {
    let index = sidx_fixture(0, 0, false, &[(4, 1000), (4, 2000)]);
    let start = 4 + index.len();
    let (url, server) = serve_byte_ranges([b"INIT".as_slice(), &index, b"AAAABBBB"].concat(), 4);
    let xml = format!(
        r#"<MPD><Period><Representation mimeType="video/mp4"><SegmentBase indexRange="4-{}"><Initialization range="0-3"/></SegmentBase></Representation></Period></MPD>"#,
        start - 1
    );
    let mut track = parse_mpd(&xml, &url).unwrap().representations.remove(0);
    let root = std::env::temp_dir().join(format!("dash-sidx-download-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let headers = HashMap::from([
        ("Cookie".into(), "session=sidx".into()),
        ("Authorization".into(), "Bearer sidx".into()),
    ]);
    expand_segment_base(&mut track, &headers, "", &control).unwrap();
    assert_eq!(track.media_durations, vec![1.0, 2.0]);
    assert_eq!(
        track.media_ranges,
        vec![
            Some(ByteRange {
                start: start as u64,
                length: 4
            }),
            Some(ByteRange {
                start: start as u64 + 4,
                length: 4
            })
        ]
    );
    for _ in 0..2 {
        expand_segment_base(&mut track, &headers, "", &control).unwrap();
        let (files, _) = download_dash_primary(
            &track,
            true,
            &root,
            &headers,
            "",
            &control,
            &mut DashCheckpoint::load(&root),
            None,
            3,
            1,
        )
        .unwrap();
        assert_eq!(
            files
                .iter()
                .flat_map(|path| fs::read(path).unwrap())
                .collect::<Vec<_>>(),
            b"INITAAAABBBB"
        );
    }
    for request in server.join().unwrap() {
        assert!(request.starts_with("GET /all.mp4?token=signed HTTP/1.1"));
        let request = request.to_ascii_lowercase();
        assert!(request.contains("cookie: session=sidx\r\n"));
        assert!(request.contains("authorization: bearer sidx\r\n"));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn segment_base_obeys_explicit_control_without_a_throttle_context() {
    use std::io::{Read, Write};
    let root = std::env::temp_dir().join(format!("dash-sidx-control-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    for (command, expected) in [("pause", "paused"), ("cancel", "canceled")] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/all.mp4", listener.local_addr().unwrap());
        let index = sidx_fixture(0, 0, false, &[(4, 1000)]);
        let xml = format!(
            r#"<MPD><Period><Representation><SegmentBase indexRange="0-{}"/></Representation></Period></MPD>"#,
            index.len() - 1
        );
        let mut track = parse_mpd(&xml, &url).unwrap().representations.remove(0);
        let original = track.clone();
        fs::write(&control, command).unwrap();
        assert_eq!(
            expand_segment_base(&mut track, &HashMap::new(), "", &control).unwrap_err(),
            expected
        );
        fs::write(&control, "run").unwrap();
        let server_control = control.clone();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut header = [0u8; 1];
            let mut received = Vec::new();
            while !received.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut header).unwrap();
                received.push(header[0]);
            }
            fs::write(server_control, command).unwrap();
            let _ = write!(socket, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", index.len() - 1, index.len() + 4, index.len());
            let _ = socket.write_all(&index);
        });
        assert_eq!(
            expand_segment_base(&mut track, &HashMap::new(), "", &control).unwrap_err(),
            expected
        );
        assert_eq!(track, original);
        server.join().unwrap();
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn ranged_primary_downloads_exact_bytes_and_resumes_only_matching_ranges() {
    let (url, server) = serve_byte_ranges(b"INITAAAABBBBCCCC".to_vec(), 4);
    let root = std::env::temp_dir().join(format!("dash-ranges-primary-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let xml = r#"<MPD><Period><Representation id="v" mimeType="video/mp4"><SegmentList duration="1"><Initialization range="0-3"/><SegmentURL mediaRange="4-7"/><SegmentURL mediaRange="8-11"/></SegmentList></Representation></Period></MPD>"#;
    let mut track = parse_mpd(xml, &url).unwrap().representations.remove(0);
    let headers = HashMap::from([
        ("Cookie".into(), "session=test".into()),
        ("Authorization".into(), "Bearer test".into()),
    ]);
    let (files, audio) = download_dash_primary(
        &track,
        true,
        &root,
        &headers,
        "",
        &control,
        &mut DashCheckpoint::load(&root),
        None,
        3,
        1,
    )
    .unwrap();
    assert!(audio.is_none());
    assert_eq!(
        files
            .iter()
            .map(|p| fs::read(p).unwrap())
            .collect::<Vec<_>>(),
        vec![b"INIT", b"AAAA", b"BBBB"]
    );
    download_dash_primary(
        &track,
        true,
        &root,
        &headers,
        "",
        &control,
        &mut DashCheckpoint::load(&root),
        None,
        3,
        1,
    )
    .unwrap();
    track.media_ranges[1] = Some(ByteRange {
        start: 12,
        length: 4,
    });
    download_dash_primary(
        &track,
        true,
        &root,
        &headers,
        "",
        &control,
        &mut DashCheckpoint::load(&root),
        None,
        3,
        1,
    )
    .unwrap();
    assert_eq!(fs::read(&files[2]).unwrap(), b"CCCC");
    let seen = server.join().unwrap();
    for (request, range) in seen.iter().zip(["0-3", "4-7", "8-11", "12-15"]) {
        assert!(
            request.starts_with("GET /all.mp4?token=signed HTTP/1.1"),
            "{request}"
        );
        let request = request.to_ascii_lowercase();
        assert!(
            request.contains(&format!("range: bytes={range}\r\n")),
            "{request}"
        );
        assert!(request.contains("cookie: session=test\r\n"), "{request}");
        assert!(
            request.contains("authorization: bearer test\r\n"),
            "{request}"
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn dash_batch_thresholds_commit_before_a_failed_final_batch() {
    for (count, bytes) in [(32, 1), (1, 64 * 1024 * 1024)] {
        let root = std::env::temp_dir().join(format!("dash-batch-{}-{count}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let mut vod = DashCheckpoint::load(&root);
        let (sender, receiver) = std::sync::mpsc::channel();
        for index in 0..count + 2 {
            let path = root.join(index.to_string());
            let size = if index < count { bytes } else { 1 };
            if index <= count {
                fs::File::create(&path).unwrap().set_len(size).unwrap();
            }
            sender
                .send(LandedSegment {
                    path,
                    identity: "v".into(),
                    size,
                    init: false,
                })
                .unwrap();
        }
        drop(sender);
        assert!(commit_vod_segments(receiver, &root, &mut vod).is_err());
        assert_eq!(vod.records.len(), count);
        let restored = DashCheckpoint::load(&root);
        assert_eq!(restored.records, vod.records);
        for index in 0..count {
            assert!(restored.can_reuse(&index.to_string(), "v", bytes));
        }
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn idle_dash_batch_attempts_sync_while_the_sender_is_open() {
    use std::sync::mpsc;
    let (sender, receiver) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    let root = std::env::temp_dir().join(format!("dash-idle-batch-{}", std::process::id()));
    let mut vod = DashCheckpoint::load(&root);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            finished
                .send(commit_vod_segments(receiver, &root, &mut vod))
                .unwrap()
        });
        sender
            .send(LandedSegment {
                path: root.join("missing"),
                identity: "not-durable".into(),
                size: 1,
                init: false,
            })
            .unwrap();
        // The missing file makes the timer-triggered sync observable without polling the disk.
        let attempted = result.recv_timeout(std::time::Duration::from_secs(10));
        drop(sender);
        assert!(attempted.unwrap().is_err());
    });
    assert!(vod.records.is_empty());
}

#[test]
fn dash_exact_variant_selects_equal_quality_by_id_or_distinguishing_url() {
    let period = r#"<Period duration="PT1S"><AdaptationSet mimeType="video/mp4"><SegmentTemplate duration="1" media="seg-$Number$.m4s"/><Representation id="a" height="1080" bandwidth="5000000"><BaseURL>a/</BaseURL></Representation><Representation id="b" height="1080" bandwidth="5000000"><BaseURL>b/</BaseURL></Representation></AdaptationSet></Period>"#;
    let manifest = parse_mpd(
        &format!("<MPD>{period}{period}</MPD>"),
        "https://cdn.test/m.mpd",
    )
    .unwrap();
    let first = &manifest.representations[..2];
    for id in [
        "b",
        "https://cdn.test/b/",
        "https://cdn.test/b/seg-$Number$.m4s",
        "https://cdn.test/b/seg-1.m4s",
    ] {
        let selected = select_video(first, 5_000_000, 1080, id).unwrap();
        assert_eq!(selected.id, "b");
        assert!(period_parts(&manifest, selected, id)
            .unwrap()
            .iter()
            .all(|rep| rep.id == "b"));
    }
    assert_eq!(select_video(first, 5_000_000, 1080, "B").unwrap().id, "a");
}

#[test]
fn failed_range_replacement_cannot_reuse_an_old_checkpoint_after_restart() {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/all.mp4", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        for (start, body, broken) in [
            (0, "AAAA", false),
            (4, "BBBB", true),
            (4, "BBBB", true),
            (4, "BBBB", true),
            (0, "AAAA", false),
        ] {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut request = String::new();
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                request.push_str(&line);
            }
            assert!(request
                .to_ascii_lowercase()
                .contains(&format!("range: bytes={start}-{}\r\n", start + 3)));
            if broken {
                // Exactly four file bytes arrive, then chunk framing fails.
                write!(socket, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/8\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\n{body}\r\nZ\r\n", start + 3).unwrap();
            } else {
                write!(socket, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/8\r\nContent-Length: 4\r\nConnection: close\r\n\r\n{body}", start + 3).unwrap();
            }
        }
    });
    let root = std::env::temp_dir().join(format!("dash-ranges-restart-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let dest = root.join("seg-0000.m4s");
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let fetch = |start| {
        let track = Representation {
            id: "v".into(),
            mime: "video/mp4".into(),
            media: vec![url.clone()],
            media_ranges: vec![Some(ByteRange { start, length: 4 })],
            ..Default::default()
        };
        download_dash_primary(
            &track,
            true,
            &root,
            &HashMap::new(),
            "",
            &control,
            &mut DashCheckpoint::load(&root),
            None,
            1,
            1,
        )
    };
    fetch(0).unwrap();
    assert!(fetch(4).is_err());
    assert_eq!(fs::read(&dest).unwrap(), b"AAAA");
    let old_identity = dash_file_identity(
        "video",
        "0",
        "v",
        &url,
        Some(ByteRange {
            start: 0,
            length: 4,
        }),
        "video/mp4",
    );
    assert!(!DashCheckpoint::load(&root).can_reuse("seg-0000.m4s", &old_identity, 4));
    assert!(!super::super::preview::is_ready(&root, "seg-0000.m4s"));
    fetch(0).unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"AAAA");
    server.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn ranged_audio_and_subtitles_use_the_same_checked_download_path() {
    let body = b"INITAAAABBBB";
    let (url, audio_server) = serve_byte_ranges(body.to_vec(), 3);
    let root = std::env::temp_dir().join(format!("dash-ranges-tracks-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let xml = r#"<MPD><Period><Representation id="a" mimeType="audio/mp4"><SegmentList duration="1"><Initialization range="0-3"/><SegmentURL mediaRange="4-7"/><SegmentURL mediaRange="8-11"/></SegmentList></Representation></Period></MPD>"#;
    let track = parse_mpd(xml, &url).unwrap().representations.remove(0);
    let mut output = LiveDashTrack::default();
    output
        .append(
            &track,
            false,
            "audio",
            &root,
            &root,
            &HashMap::new(),
            "",
            &control,
            &mut DashCheckpoint::load(&root),
            None,
            &LiveDashTrack::default(),
        )
        .unwrap();
    assert_eq!(
        output
            .files
            .iter()
            .map(|p| fs::read(p).unwrap())
            .collect::<Vec<_>>(),
        vec![b"INIT", b"AAAA", b"BBBB"]
    );
    audio_server.join().unwrap();
    let cue = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nrange subtitle\n";
    let (url, sub_server) = serve_byte_ranges([b"unused".as_slice(), cue, b"trailer"].concat(), 1);
    let xml = format!(
        r#"<MPD><Period><Representation id="s" mimeType="text/vtt"><SegmentList><SegmentURL mediaRange="6-{}"/></SegmentList></Representation></Period></MPD>"#,
        6 + cue.len() - 1
    );
    let track = parse_mpd(&xml, &url).unwrap().representations.remove(0);
    let output = download_dash_subtitle_track(
        &track,
        &root.join("subs"),
        "en",
        &HashMap::new(),
        "",
        &control,
        &root,
        &mut DashCheckpoint::load(&root),
    )
    .unwrap();
    assert!(fs::read_to_string(output)
        .unwrap()
        .contains("range subtitle"));
    sub_server.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "requires real FFmpeg; configure HLS_FFMPEG and run explicitly"]
fn real_ffmpeg_segment_base_preserves_selected_av_and_timestamps() {
    let ffmpeg = crate::media::merge::locate_ffmpeg().expect("configure HLS_FFMPEG");
    let root = std::env::temp_dir().join(format!("dash-sidx-real-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let mut files = HashMap::new();
    let mut representations = String::new();
    let mut sources = Vec::new();
    let mut expected_tracks = Vec::new();
    // Two manifests, four AV indices, two init ranges and one optional subtitle index.
    let mut request_count = 9;
    for (kind, input, codec) in [
        ("video", "testsrc2=size=128x72:rate=10", "mpeg4"),
        ("audio", "sine=frequency=440:sample_rate=48000", "aac"),
    ] {
        let source = root.join(format!("{kind}.mp4"));
        let mut command = Command::new(&ffmpeg);
        command.args([
            "-v", "error", "-nostdin", "-y", "-f", "lavfi", "-i", input, "-t", "2",
        ]);
        if kind == "video" {
            command.args(["-an", "-c:v", codec, "-g", "10"]);
        } else {
            command.args(["-vn", "-c:a", codec, "-ac", "1"]);
        }
        let generated = command
            .args([
                "-movflags",
                "empty_moov+default_base_moof+frag_keyframe+global_sidx",
                "-frag_duration",
                "1000000",
            ])
            .arg(&source)
            .output()
            .unwrap();
        assert!(
            generated.status.success(),
            "{}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let bytes = fs::read(&source).unwrap();
        let mut cursor = 0;
        let mut index = None;
        while cursor < bytes.len() {
            let size = u32::from_be_bytes(bytes[cursor..cursor + 4].try_into().unwrap()) as usize;
            assert!(size >= 8 && size <= bytes.len() - cursor);
            if &bytes[cursor + 4..cursor + 8] == b"sidx" {
                index = Some((cursor, size));
                break;
            }
            cursor += size;
        }
        let (start, size) = index.expect("FFmpeg must generate a global SIDX");
        let references = parse_sidx(&bytes[start..start + size], start as u64).unwrap();
        assert!(references.len() >= 2);
        let mut expected = bytes[..start].to_vec();
        for (range, _) in &references {
            expected.extend_from_slice(
                &bytes[range.start as usize..(range.start + range.length) as usize],
            );
        }
        expected_tracks.push((kind, references.len(), expected));
        request_count += references.len();
        representations.push_str(&format!(r#"<AdaptationSet mimeType="{kind}/mp4" contentType="{kind}"><Representation id="{kind}" bandwidth="1000"><BaseURL>{kind}.mp4?token=signed</BaseURL><SegmentBase indexRange="{start}-{}"><Initialization range="0-{}"/></SegmentBase></Representation></AdaptationSet>"#, start + size - 1, start - 1));
        files.insert(format!("/{kind}.mp4?token=signed"), bytes);
        sources.push(source);
    }
    // Unselected video is never fetched; disabled subtitles are not fetched either.
    representations.push_str(r#"<AdaptationSet mimeType="video/mp4"><Representation id="unused" bandwidth="1"><BaseURL>unused.mp4</BaseURL><SegmentBase indexRange="0-43"/></Representation></AdaptationSet><AdaptationSet mimeType="text/vtt"><Representation id="sub"><BaseURL>optional-sub.mp4</BaseURL><SegmentBase indexRange="0-43"/></Representation></AdaptationSet>"#);
    files.insert("/optional-sub.mp4".into(), vec![0; 44]);
    files.insert(
        "/manifest.mpd".into(),
        format!("<MPD><Period>{representations}</Period></MPD>").into_bytes(),
    );
    let (base, server) = serve_dash_files(files, request_count);
    let task = root.join("task");
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let headers = HashMap::from([
        ("Cookie".into(), "session=real".into()),
        ("Authorization".into(), "Bearer real".into()),
    ]);
    let url = format!("{base}/manifest.mpd");
    let output = download_dash_selected(
        &url, &headers, "", &task, &control, 0, 0, "", false, "audio", 4, 0,
    )
    .unwrap();
    // A restart rechecks indices but reuses persisted media. A malformed
    // optional subtitle index must not fail an otherwise complete AV task.
    assert_eq!(
        download_dash_selected(&url, &headers, "", &task, &control, 0, 0, "", true, "audio", 4, 0)
            .unwrap(),
        output
    );
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), request_count);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.contains("/optional-sub.mp4 "))
            .count(),
        1
    );
    for request in requests {
        assert!(!request.contains("unused"));
        let request = request.to_ascii_lowercase();
        assert!(request.contains("cookie: session=real\r\n"));
        assert!(request.contains("authorization: bearer real\r\n"));
    }
    for (kind, count, expected) in expected_tracks {
        let dir = if kind == "video" {
            task.clone()
        } else {
            task.join("audio")
        };
        let mut downloaded = fs::read(dir.join("init.mp4")).unwrap();
        for index in 0..count {
            let slot = index + usize::from(kind == "video");
            downloaded.extend(fs::read(dir.join(format!("seg-{slot:04}.m4s"))).unwrap());
        }
        assert!(
            downloaded == expected,
            "downloaded {kind} ranges must match source bytes"
        );
    }
    // Compare AAC against an independent whole-file remux: MP4 muxing
    // trims declared terminal padding that the fragmented source decoder
    // can still emit. Compare all PCM samples and timestamps after the
    // same container transition, rather than ignoring the final frame.
    let reference = root.join("reference.mp4");
    let remuxed = Command::new(&ffmpeg)
        .args(["-v", "error", "-nostdin", "-y", "-i"])
        .arg(&sources[0])
        .arg("-i")
        .arg(&sources[1])
        .args([
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c",
            "copy",
            "-movflags",
            "+faststart",
        ])
        .arg(&reference)
        .output()
        .unwrap();
    assert!(
        remuxed.status.success(),
        "{}",
        String::from_utf8_lossy(&remuxed.stderr)
    );
    let decode = |path: &Path, stream: &str| {
        let result = Command::new(&ffmpeg)
            .args(["-v", "error", "-nostdin", "-copyts", "-i"])
            .arg(path)
            .args(["-map", stream, "-f", "framemd5", "-"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let decoded = String::from_utf8(result.stdout).unwrap();
        let timebase = decoded
            .lines()
            .find(|line| line.starts_with("#tb "))
            .unwrap()
            .to_string();
        let frames = decoded
            .lines()
            .filter(|line| !line.starts_with('#') && !line.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>();
        (timebase, frames)
    };
    let video = decode(&sources[0], "0:v:0");
    assert_eq!(video.1.len(), 20);
    assert_eq!(decode(&output, "0:v:0"), video);
    let audio = decode(&reference, "0:a:0");
    assert!(audio.1.len() >= 90);
    assert_eq!(decode(&output, "0:a:0"), audio);
    eprintln!("SIDX AV: {} video frames, {} audio frames; exact downloaded ranges, decoded hashes and timestamps match whole-file reference", video.1.len(), audio.1.len());
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "requires real FFmpeg; configure HLS_FFMPEG and run explicitly"]
fn real_ffmpeg_ranged_fmp4_preserves_decoded_frames() {
    let ffmpeg = crate::media::merge::locate_ffmpeg().expect("configure HLS_FFMPEG");
    let root = std::env::temp_dir().join(format!("dash-ranges-real-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let source = root.join("source.mp4");
    let generated = Command::new(&ffmpeg)
        .args([
            "-v",
            "error",
            "-nostdin",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=128x72:rate=10",
            "-t",
            "2",
            "-an",
            "-c:v",
            "mpeg4",
            "-g",
            "10",
            "-movflags",
            "empty_moov+default_base_moof+frag_keyframe",
        ])
        .arg(&source)
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let bytes = fs::read(&source).unwrap();
    let mut moofs = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        let size = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        assert!(size >= 8 && size <= bytes.len() - offset);
        if &bytes[offset + 4..offset + 8] == b"moof" {
            moofs.push(offset);
        }
        offset += size;
    }
    assert_eq!(moofs.len(), 2);
    let (url, server) = serve_byte_ranges(bytes.clone(), 3);
    let xml = format!(
        r#"<MPD><Period><Representation id="v" mimeType="video/mp4"><SegmentList duration="1"><Initialization range="0-{}"/><SegmentURL mediaRange="{}-{}"/><SegmentURL mediaRange="{}-{}"/></SegmentList></Representation></Period></MPD>"#,
        moofs[0] - 1,
        moofs[0],
        moofs[1] - 1,
        moofs[1],
        bytes.len() - 1
    );
    let track = parse_mpd(&xml, &url).unwrap().representations.remove(0);
    let task = root.join("task");
    fs::create_dir_all(&task).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let mut vod = DashCheckpoint::load(&task);
    let (files, _) = download_dash_primary(
        &track,
        true,
        &task,
        &HashMap::new(),
        "",
        &control,
        &mut vod,
        None,
        3,
        2,
    )
    .unwrap();
    server.join().unwrap();
    assert_eq!(
        files
            .iter()
            .flat_map(|path| fs::read(path).unwrap())
            .collect::<Vec<_>>(),
        bytes
    );
    write_dash_playlist(&task, &files).unwrap();
    let output = finish_dash(
        &task,
        false,
        None,
        Vec::new(),
        &HashMap::new(),
        "",
        &control,
        &mut vod,
    )
    .unwrap();
    let decode = |path: &Path| {
        let result = Command::new(&ffmpeg)
            .args(["-v", "error", "-nostdin", "-i"])
            .arg(path)
            .args(["-map", "0:v:0", "-f", "framemd5", "-"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout)
            .unwrap()
            .lines()
            .filter(|line| !line.starts_with('#') && !line.is_empty())
            .map(|line| line.rsplit(',').next().unwrap().trim().to_string())
            .collect::<Vec<_>>()
    };
    let expected = decode(&source);
    assert_eq!(expected.len(), 20);
    assert_eq!(decode(&output), expected);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn separate_vod_audio_opens_preview_before_track_completion() {
    use std::sync::{Arc, Mutex};
    let root = std::env::temp_dir().join(format!(
        "dash-interleaved-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let preview_seen = Arc::new(Mutex::new(false));
    let server_preview_seen = Arc::clone(&preview_seen);
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let server_requests = Arc::clone(&requests);
    let server_root = root.clone();
    let origin = super::super::harness::serve_dynamic(Arc::new(move |path, _| {
        server_requests.lock().unwrap().push(path.to_string());
        if path == "/a1.m4s" {
            *server_preview_seen.lock().unwrap() = server_root.join("preview.m3u8").is_file();
            fs::write(server_root.join("control"), "pause").unwrap();
        }
        Some(if path == "/manifest.mpd" {
            br#"<MPD type="static" mediaPresentationDuration="PT8S"><Period>
<AdaptationSet mimeType="video/mp4" contentType="video"><Representation id="v" bandwidth="800000"><SegmentList duration="4" timescale="1"><Initialization sourceURL="vi.mp4"/><SegmentURL media="v0.m4s"/><SegmentURL media="v1.m4s"/></SegmentList></Representation></AdaptationSet>
<AdaptationSet mimeType="audio/mp4" contentType="audio"><Representation id="a" bandwidth="64000"><SegmentList duration="1" timescale="1"><Initialization sourceURL="ai.mp4"/><SegmentURL media="a0.m4s"/><SegmentURL media="a1.m4s"/><SegmentURL media="a2.m4s"/></SegmentList></Representation></AdaptationSet>
</Period></MPD>"#.to_vec()
        } else {
            b"fragment bytes".to_vec()
        })
    }));
    let error = download_dash_selected(
        &format!("{}/manifest.mpd", origin.base),
        &HashMap::new(),
        "",
        &root,
        &control,
        0,
        0,
        "",
        false,
        "",
        1,
        0,
    )
    .unwrap_err();
    assert_eq!(error, "paused");
    assert!(*preview_seen.lock().unwrap());
    assert_eq!(
        fs::read(root.join("seg-0001.m4s")).unwrap(),
        b"fragment bytes"
    );
    assert_eq!(
        fs::read(root.join("audio/seg-0000.m4s")).unwrap(),
        b"fragment bytes"
    );
    let durable = DashCheckpoint::load(&root);
    assert!(durable.records.contains_key("seg-0001.m4s"));
    assert!(durable.records.contains_key("audio/seg-0000.m4s"));
    assert!(!durable.records.contains_key("audio/seg-0001.m4s"));
    assert!(!root.join("audio/seg-0002.m4s").exists());
    let requests = requests.lock().unwrap();
    let video = requests.iter().position(|path| path == "/v0.m4s").unwrap();
    let audio = requests.iter().position(|path| path == "/a1.m4s").unwrap();
    assert!(video < audio);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn progressive_dash_playlist_keeps_real_durations_and_only_ends_when_complete() {
    let root = std::env::temp_dir().join(format!(
        "dash-preview-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let files = vec![
        root.join("init.mp4"),
        root.join("seg-0001.m4s"),
        root.join("seg-0002.m4s"),
    ];
    let durations = [1.25, 5.5, 0.75];
    let path = root.join("preview-video.m3u8");
    assert!(!write_dash_preview_track(&path, &files, &[], false).unwrap());
    assert!(!path.exists());
    assert!(write_dash_preview_track(&path, &files[..2], &durations, false).unwrap());
    let first = fs::read_to_string(&path).unwrap();
    assert!(first.contains("#EXTINF:1.250000,") && first.contains("#EXT-X-TARGETDURATION:6"));
    assert!(!first.contains("#EXT-X-ENDLIST"));
    assert!(write_dash_preview_track(&path, &files, &durations, true).unwrap());
    let last = fs::read_to_string(&path).unwrap();
    assert!(last.contains("#EXTINF:5.500000,") && last.contains("#EXT-X-TARGETDURATION:6"));
    assert!(last.contains("#EXT-X-ENDLIST"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn self_closing_video_representations_do_not_consume_following_audio_template() {
    let xml = r#"<MPD type="static" mediaPresentationDuration="PT8S"><Period>
<AdaptationSet mimeType="video/mp4" contentType="video">
<SegmentTemplate duration="120" timescale="30" media="$RepresentationID$/$Number$.m4v" initialization="$RepresentationID$/0.m4v"/>
<Representation id="low" height="180" bandwidth="250000"/>
<Representation id="high" height="720" bandwidth="4000000"/>
</AdaptationSet><AdaptationSet mimeType="audio/mp4" contentType="audio">
<SegmentTemplate duration="192512" timescale="48000" media="$RepresentationID$/$Number$.m4a" initialization="$RepresentationID$/0.m4a"/>
<Representation id="audio" bandwidth="64000"><AudioChannelConfiguration value="2"/></Representation>
</AdaptationSet></Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/manifest.mpd").unwrap();
    assert_eq!(parsed.representations.len(), 3);
    let low = &parsed.representations[0];
    assert_eq!(low.mime, "video/mp4");
    assert_eq!(low.init.as_deref(), Some("https://cdn.test/low/0.m4v"));
    assert_eq!(
        low.media,
        ["https://cdn.test/low/1.m4v", "https://cdn.test/low/2.m4v"]
    );
    let audio = &parsed.representations[2];
    assert_eq!(audio.mime, "audio/mp4");
    assert_eq!(audio.init.as_deref(), Some("https://cdn.test/audio/0.m4a"));
}

#[test]
fn fixed_duration_templates_download_every_video_and_audio_segment() {
    let xml = r#"<?xml version="1.0"?><MPD type="static" mediaPresentationDuration="PT4.0S"><Period start="PT0S">
<AdaptationSet contentType="video"><Representation id="low" mimeType="video/mp4" height="180" bandwidth="300000"><SegmentTemplate timescale="1000000" duration="1000000" initialization="init-$RepresentationID$.m4s" media="chunk-$RepresentationID$-$Number%05d$.m4s" startNumber="1"></SegmentTemplate></Representation></AdaptationSet>
<AdaptationSet contentType="audio"><SegmentTemplate timescale="48000" duration="48000" initialization="init-$RepresentationID$.m4s" media="chunk-$RepresentationID$-$Number%05d$.m4s" startNumber="3"/><Representation id="audio" mimeType="audio/mp4" bandwidth="69000"/></AdaptationSet>
</Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/manifest.mpd").unwrap();
    for (representation, first) in parsed.representations.iter().zip([1, 3]) {
        assert_eq!(representation.media.len(), 4);
        assert_eq!(
            representation.media,
            (first..first + 4)
                .map(|number| format!(
                    "https://cdn.test/chunk-{}-{number:05}.m4s",
                    representation.id
                ))
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn fixed_duration_templates_respect_period_boundaries_and_partial_last_segment() {
    for period in ["start=\"PT2S\" duration=\"PT2.5S\"", "start=\"PT2S\""] {
        let xml = format!(
            r#"<MPD type="static" mediaPresentationDuration="PT4.5S"><Period {period}><AdaptationSet><Representation id="v" mimeType="video/mp4"><SegmentTemplate duration="10" timescale="10" presentationTimeOffset="20" media="$Time$.m4s"/></Representation></AdaptationSet></Period></MPD>"#
        );
        let parsed = parse_mpd(&xml, "https://cdn.test/manifest.mpd").unwrap();
        assert_eq!(
            parsed.representations[0].media_durations,
            vec![1.0, 1.0, 0.5]
        );
        assert_eq!(
            parsed.representations[0].media,
            [
                "https://cdn.test/20.m4s",
                "https://cdn.test/30.m4s",
                "https://cdn.test/40.m4s"
            ]
        );
    }
    let xml = r#"<MPD type="static" mediaPresentationDuration="PT20S"><Period start="PT2S"><AdaptationSet><Representation id="v"><SegmentTemplate duration="1" media="$Number$.m4s"/></Representation></AdaptationSet></Period><Period start="PT4.5S"/></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/manifest.mpd").unwrap();
    assert_eq!(parsed.period_count, 2);
    assert_eq!(
        parsed.representations[0].media_durations,
        vec![1.0, 1.0, 0.5]
    );
    // The empty second Period cannot continue the track: fail with a clear error.
    assert!(period_parts(&parsed, &parsed.representations[0], "")
        .unwrap_err()
        .contains("第 2 个 Period"));
}

#[test]
fn selected_height_distinguishes_equal_bandwidth_video_tracks() {
    let xml = r#"<MPD><Period><AdaptationSet mimeType="video/mp4"><Representation id="high" height="720" bandwidth="500000"/><Representation id="low" height="360" bandwidth="500000"/></AdaptationSet></Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/manifest.mpd").unwrap();
    assert_eq!(
        select_video(&parsed.representations, 500000, 360, "")
            .unwrap()
            .id,
        "low"
    );
    assert_eq!(
        select_video(&parsed.representations, 0, 720, "")
            .unwrap()
            .id,
        "high"
    );
}

#[test]
fn parses_static_representation_and_segment_list() {
    let xml = r#"<MPD type="static"><Period><AdaptationSet><Representation id="v" bandwidth="2000000" mimeType="video/mp4"><BaseURL>https://cdn.test/v/</BaseURL><SegmentList><SegmentURL media="init.mp4"/><SegmentURL media="1.m4s"/></SegmentList></Representation></AdaptationSet></Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/manifest.mpd").unwrap();
    assert_eq!(parsed.period_count, 1);
    assert!(!parsed.dynamic);
    assert_eq!(
        parsed.representations[0].media[0],
        "https://cdn.test/v/init.mp4"
    );
}

#[test]
fn representation_level_segment_template_segments_are_all_expanded() {
    // The old `block.split("<SegmentURL")` loop also inspected chunk 0 --
    // the text before the first `<SegmentURL` -- which for a
    // Representation-level `<SegmentTemplate>` still carries that
    // template's own `media` attribute.  The raw `$...$` template was
    // pushed as a segment URL, so every fetch of it failed and aborted the
    // download.
    let xml = r#"<MPD type="static"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="800000"><BaseURL>https://cdn.test/v1/</BaseURL><SegmentTemplate timescale="90000" initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/$Number%05d$.m4s" startNumber="1"><SegmentTimeline><S t="0" d="180000"/><S t="180000" d="180000"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/manifest.mpd").unwrap();
    assert_eq!(
        parsed.representations[0].media,
        vec![
            "https://cdn.test/v1/v1/00001.m4s",
            "https://cdn.test/v1/v1/00002.m4s",
        ],
        "a raw $...$ template must never reach the segment list"
    );
}

#[test]
fn a_stopped_control_sentinel_surfaces_as_an_error_not_a_completion() {
    // The static branch used to `break` out of its segment loop and then
    // merge only the segments fetched so far into a "successful"
    // merged.mp4, so the sentinel itself has to name the failure the way
    // the HLS path does.
    let root = std::env::temp_dir().join(format!("dash-control-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    std::fs::write(&control, "pause").unwrap();
    assert_eq!(control_stop_error(&control), "paused");
    std::fs::write(&control, "cancel").unwrap();
    assert_eq!(control_stop_error(&control), "canceled");
    // A missing control file reads as "run", which must never be a stop.
    assert_eq!(control_stop_error(&root.join("absent")), "canceled");
    assert_eq!(read_control(&control), "cancel");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn expands_adaptation_set_segment_timeline() {
    let xml = r#"<MPD type="static"><Period>
<AdaptationSet mimeType="video/mp4">
<SegmentTemplate timescale="90000" initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/$Number%05d$.m4s" startNumber="1">
<SegmentTimeline><S t="0" d="180000" r="2"/><S d="90000"/></SegmentTimeline>
</SegmentTemplate>
<Representation id="v1" bandwidth="800000"/>
</AdaptationSet></Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/manifest.mpd").unwrap();
    assert_eq!(
        parsed.representations[0].init.as_deref(),
        Some("https://cdn.test/v1/init.mp4")
    );
    assert_eq!(parsed.representations[0].mime, "video/mp4");
    assert_eq!(
        parsed.representations[0].media,
        vec![
            "https://cdn.test/v1/00001.m4s",
            "https://cdn.test/v1/00002.m4s",
            "https://cdn.test/v1/00003.m4s",
            "https://cdn.test/v1/00004.m4s",
        ]
    );
}

#[test]
fn multi_period_stitches_same_codec_and_rejects_codec_changes() {
    for codec in ["avc1.64001f", "hvc1"] {
        let xml = format!(
            r#"<MPD type="static"><Period><AdaptationSet><Representation id="v" bandwidth="1" codecs="avc1.4d401e" mimeType="video/mp4"><SegmentURL media="a.m4s"/></Representation></AdaptationSet></Period><Period><AdaptationSet><Representation id="v2" bandwidth="1" codecs="{codec}" mimeType="video/mp4"><SegmentURL media="b.m4s"/></Representation></AdaptationSet></Period></MPD>"#
        );
        let parsed = parse_mpd(&xml, "https://cdn.test/manifest.mpd").unwrap();
        let stitched =
            period_parts(&parsed, &parsed.representations[0], "").and_then(concat_period_parts);
        if codec == "hvc1" {
            assert!(stitched.unwrap_err().contains("编码"));
            let mut options = parsed.clone();
            let mut compatible = options.representations[1].clone();
            compatible.codecs = "avc1.64001f".into();
            compatible.bandwidth = 2;
            compatible.media = vec!["https://cdn.test/compatible.m4s".into()];
            options.representations.push(compatible);
            let selected = period_parts(&options, &options.representations[0], "").unwrap();
            assert_eq!(
                concat_period_parts(selected).unwrap().media.last().unwrap(),
                "https://cdn.test/compatible.m4s"
            );
        } else {
            assert_eq!(
                stitched.unwrap().media,
                ["https://cdn.test/a.m4s", "https://cdn.test/b.m4s"]
            );
        }
    }
}

#[test]
fn multi_period_template_and_list_match_tracks_and_inline_period_inits() {
    // Period 1: SegmentTemplate (number, fixed duration) under its own BaseURL.
    // Period 2: no @start (follows Period 1), SegmentList with a different init.
    // Period 3: SegmentTemplate + SegmentTimeline reusing Period 1's init URL.
    let xml = r#"<MPD type="static" mediaPresentationDuration="PT9S"><BaseURL>https://cdn.test/root/</BaseURL>
<Period id="p1" start="PT0S" duration="PT4S"><BaseURL>main/</BaseURL>
 <AdaptationSet contentType="video" mimeType="video/mp4" codecs="avc1.64001f">
  <SegmentTemplate timescale="1" duration="2" initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/$Number$.m4s"/>
  <Representation id="hi" bandwidth="3000000" height="720"/><Representation id="lo" bandwidth="800000" height="360"/>
 </AdaptationSet>
 <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="en" codecs="mp4a.40.2"><Representation id="en" bandwidth="128000"><SegmentTemplate duration="2" initialization="a-en/init.mp4" media="a-en/$Number$.m4s"/></Representation></AdaptationSet>
 <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="ja" codecs="mp4a.40.2"><Representation id="ja" bandwidth="128000"><SegmentTemplate duration="2" initialization="a-ja/init.mp4" media="a-ja/$Number$.m4s"/></Representation></AdaptationSet>
</Period>
<Period id="ad"><BaseURL>https://ads.test/break/</BaseURL>
 <AdaptationSet mimeType="video/mp4" codecs="avc1.4d401e"><Representation id="ad-hi" bandwidth="2500000" height="720"><SegmentList duration="1"><Initialization sourceURL="ad-init.mp4"/><SegmentURL media="ad1.m4s"/><SegmentURL media="ad2.m4s"/></SegmentList></Representation><Representation id="ad-lo" bandwidth="700000" height="360"><SegmentList duration="1"><Initialization sourceURL="ad-lo-init.mp4"/><SegmentURL media="lo1.m4s"/><SegmentURL media="lo2.m4s"/></SegmentList></Representation></AdaptationSet>
 <AdaptationSet mimeType="audio/mp4" lang="ja"><Representation id="ad-ja" bandwidth="96000"><SegmentList duration="2"><Initialization sourceURL="ja-init.mp4"/><SegmentURL media="ja1.m4s"/></SegmentList></Representation></AdaptationSet>
 <AdaptationSet mimeType="audio/mp4" lang="en"><Representation id="ad-en" bandwidth="96000"><SegmentList duration="2"><Initialization sourceURL="en-init.mp4"/><SegmentURL media="en1.m4s"/></SegmentList></Representation></AdaptationSet>
</Period>
<Period id="p2" start="PT6S"><BaseURL>main/</BaseURL>
 <AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="lo" bandwidth="800000" height="360"><SegmentTemplate timescale="10" initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/t$Time$.m4s" presentationTimeOffset="60"><SegmentTimeline><S t="60" d="20" r="-1"/></SegmentTimeline></SegmentTemplate></Representation><Representation id="hi" bandwidth="3000000" height="720"><SegmentTemplate timescale="10" initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/t$Time$.m4s" presentationTimeOffset="60"><SegmentTimeline><S t="60" d="20" r="-1"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet>
 <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="en"><Representation id="en" bandwidth="128000"><SegmentTemplate duration="3" initialization="a-en/init.mp4" media="a-en/$Number$.m4s"/></Representation></AdaptationSet>
</Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/manifest.mpd").unwrap();
    assert_eq!(parsed.period_count, 3);
    // Track pickers only offer the first Period's choices.
    assert_eq!(representation_choices(&parsed).len(), 2);
    assert_eq!(audio_choices(&parsed).len(), 2);
    let first: Vec<_> = parsed
        .representations
        .iter()
        .filter(|item| item.period == 0)
        .cloned()
        .collect();
    let video = select_video(&first, 3_000_000, 720, "").unwrap();
    let video = concat_period_parts(period_parts(&parsed, video, "").unwrap()).unwrap();
    assert_eq!(
        video.media,
        [
            "https://cdn.test/root/main/hi/1.m4s",
            "https://cdn.test/root/main/hi/2.m4s",
            "https://ads.test/break/ad-init.mp4",
            "https://ads.test/break/ad1.m4s",
            "https://ads.test/break/ad2.m4s",
            "https://cdn.test/root/main/hi/init.mp4",
            "https://cdn.test/root/main/hi/t60.m4s",
            "https://cdn.test/root/main/hi/t80.m4s",
        ]
    );
    assert_eq!(
        video.init.as_deref(),
        Some("https://cdn.test/root/main/hi/init.mp4")
    );
    assert_eq!(video.init_markers, vec![2, 5]);
    assert_eq!(
        video.media_durations,
        vec![2.0, 2.0, 0.0, 1.0, 1.0, 0.0, 2.0, 2.0]
    );
    assert_eq!(video.media_ranges.len(), video.media.len());
    // Audio follows the chosen language rather than document order.
    let audio = select_audio(&first, "ja").unwrap();
    let ja_parts = period_parts(&parsed, audio, "").unwrap();
    assert_eq!(ja_parts[1].id, "ad-ja");
    assert_eq!(
        ja_parts[2].id, "en",
        "only remaining audio continues the track"
    );
    let audio = select_audio(&first, "en").unwrap();
    let audio = concat_period_parts(period_parts(&parsed, audio, "").unwrap()).unwrap();
    assert_eq!(
        audio.media,
        [
            "https://cdn.test/root/main/a-en/1.m4s",
            "https://cdn.test/root/main/a-en/2.m4s",
            "https://ads.test/break/en-init.mp4",
            "https://ads.test/break/en1.m4s",
            "https://cdn.test/root/main/a-en/init.mp4",
            "https://cdn.test/root/main/a-en/1.m4s",
        ]
    );
}

#[test]
fn period_timing_inherits_start_and_presentation_duration() {
    let xml = r#"<MPD type="static" mediaPresentationDuration="PT7S"><Period duration="PT2S"><Representation id="v" mimeType="video/mp4"><SegmentTemplate duration="1" media="a$Number$.m4s"/></Representation></Period><Period><Representation id="v" mimeType="video/mp4"><SegmentTemplate duration="1" media="b$Number$.m4s"/></Representation></Period><Period start="PT4S"><Representation id="v" mimeType="video/mp4"><SegmentTemplate duration="2" media="c$Number$.m4s"/></Representation></Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/m.mpd").unwrap();
    let counts: Vec<_> = parsed
        .representations
        .iter()
        .map(|item| (item.period, item.media.len()))
        .collect();
    assert_eq!(counts, [(0, 2), (1, 2), (2, 2)]);
    let stitched =
        concat_period_parts(period_parts(&parsed, &parsed.representations[0], "").unwrap())
            .unwrap();
    assert!(stitched.init_markers.is_empty());
    assert_eq!(stitched.period_markers, vec![2, 4]);
    assert_eq!(stitched.media_durations, vec![1.0, 1.0, 1.0, 1.0, 2.0, 1.0]);
}

#[test]
fn formats_padded_number_templates() {
    assert_eq!(
        apply_template("seg_$Number%05d$.m4s", "v", 12, 0, 1).unwrap(),
        "seg_00012.m4s"
    );
    assert_eq!(
        apply_template("$RepresentationID$_$Number$.m4s", "v1", 3, 0, 1).unwrap(),
        "v1_3.m4s"
    );
}

#[test]
fn dash_template_tokens_formats_and_escapes() {
    for (template, expected) in [
        ("$Time%010d$", "0000000042"),
        ("$Bandwidth%08d$", "00000123"),
        ("$Number%05d$", "00007"),
        ("$$Number$$", "$Number$"),
        (
            "$RepresentationID$/$Number$/$Time$/$Bandwidth$",
            "v/7/42/123",
        ),
        ("$Number%01d$", "7"),
        ("$Number%00d$", "7"),
        ("$Number%0d$", "7"),
        ("plain.m4s", "plain.m4s"),
        ("", ""),
    ] {
        assert_eq!(apply_template(template, "v", 7, 42, 123).unwrap(), expected);
    }
    assert_eq!(
        apply_template("$RepresentationID$", "$$Number$", 7, 0, 0).unwrap(),
        "$$Number$"
    );
    assert_eq!(
        apply_template("$Time%01d$", "v", 0, u64::MAX, 0).unwrap(),
        u64::MAX.to_string()
    );
}

#[test]
fn dash_template_rejects_invalid_and_unbounded_expansion() {
    for template in [
        "$Number%01000000000d$",
        "$Number%099999999999999999999999999999999999d$",
        "$Number%033d$",
        "$Unknown$",
        "$SubNumber$",
        "$Number",
        "$",
        "$RepresentationID%05d$",
        "$Time%5d$",
        "$Bandwidth%05x$",
        "$Number%01dd$",
        "$Number%01%d$",
    ] {
        assert!(
            apply_template(template, "v", 1, 2, 3).is_err(),
            "{template}"
        );
    }
    let limit = "a".repeat(MAX_DASH_TEMPLATE_URL_BYTES);
    assert_eq!(apply_template(&limit, "v", 0, 0, 0).unwrap(), limit);
    assert!(apply_template(&format!("{limit}a"), "v", 0, 0, 0).is_err());
    assert!(apply_template(&format!("{limit}$Number$"), "v", 0, 0, 0).is_err());
    assert!(apply_template("$RepresentationID$", &format!("{limit}a"), 0, 0, 0).is_err());
    assert_eq!(
        apply_template("$Time%032d$", "v", 0, 1, 0).unwrap().len(),
        32
    );
}

#[test]
fn dash_template_errors_propagate_from_manifest_parsing() {
    for template in [
        "<SegmentTemplate initialization=\"$Unknown$\" media=\"$Number$\" duration=\"1\"/>",
        "<SegmentTemplate media=\"$Number%01000000000d$\" duration=\"1\"/>",
        "<SegmentTemplate media=\"$Unknown$\"><SegmentTimeline><S d=\"1\"/></SegmentTimeline></SegmentTemplate>",
    ] {
        let xml = format!("<MPD mediaPresentationDuration=\"PT1S\"><Period><AdaptationSet>{template}<Representation id=\"v\"/></AdaptationSet></Period></MPD>");
        assert!(parse_mpd(&xml, "https://cdn.test/video.mpd").is_err());
    }
    let xml = "<MPD type=\"dynamic\"><Period><AdaptationSet><SegmentTemplate media=\"$Unknown$\" duration=\"1\"/><Representation id=\"v\"/></AdaptationSet></Period></MPD>";
    assert!(parse_mpd(xml, "https://cdn.test/live.mpd").is_err());
}

#[test]
fn dynamic_manifest_and_update_period() {
    let xml = r#"<MPD type="dynamic" minimumUpdatePeriod="PT2.5S"><Period><AdaptationSet><Representation id="v" bandwidth="1" mimeType="video/mp4"><SegmentURL media="1.m4s"/></Representation></AdaptationSet></Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/live.mpd").unwrap();
    assert!(parsed.dynamic);
    assert_eq!(minimum_update_period(xml), Some(2.5));
}

#[test]
fn dash_live_duration_window_clock_offset_and_refresh() {
    let xml = r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" timeShiftBufferDepth="PT6S"><Period start="PT10S"><AdaptationSet><SegmentTemplate duration="4" timescale="2" presentationTimeOffset="20" startNumber="7" media="$Number$-$Time$.m4s"/><Representation id="v"/></AdaptationSet></Period></MPD>"#;
    let first = parse_mpd_at(xml, "https://cdn.test/live.mpd", 20.0).unwrap();
    let track = &first.representations[0];
    assert_eq!(
        track.media,
        [
            "https://cdn.test/9-28.m4s",
            "https://cdn.test/10-32.m4s",
            "https://cdn.test/11-36.m4s"
        ]
    );
    assert_eq!(track.media_durations, [2.0; 3]);
    let next = parse_mpd_at(xml, "https://cdn.test/live.mpd", 22.0).unwrap();
    let mut seen: HashSet<_> = track.media.iter().cloned().collect();
    let added: Vec<_> = next.representations[0]
        .media
        .iter()
        .filter(|url| seen.insert((*url).clone()))
        .collect();
    assert_eq!(added, [&"https://cdn.test/12-40.m4s".to_string()]);
    let without_offset = xml.replace(
        "presentationTimeOffset=\"20\"",
        "presentationTimeOffset=\"0\"",
    );
    let unshifted = parse_mpd_at(&without_offset, "https://cdn.test/live.mpd", 20.0).unwrap();
    assert_eq!(
        unshifted.representations[0].media_durations,
        track.media_durations
    );
    assert!(unshifted.representations[0].media[0].ends_with("/9-8.m4s"));
    assert!(parse_mpd_at(xml, "https://cdn.test/live.mpd", 9.0)
        .unwrap()
        .representations[0]
        .media
        .is_empty());
    let files = ["9-28", "10-32", "11-36", "12-40"]
        .into_iter()
        .map(|name| (format!("/{name}.m4s"), b"data".to_vec()))
        .collect();
    let (base, server) = serve_dash_files(files, 4);
    let root = std::env::temp_dir().join(format!("dash-live-window-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let mut live = LiveDashTrack::default();
    let other = LiveDashTrack::default();
    let mut checkpoint = DashCheckpoint::load(&root);
    for now in [20.0, 22.0] {
        let parsed = parse_mpd_at(xml, &format!("{base}/live.mpd"), now).unwrap();
        live.append(
            &parsed.representations[0],
            false,
            "video",
            &root,
            &root,
            &HashMap::new(),
            "",
            &control,
            &mut checkpoint,
            None,
            &other,
        )
        .unwrap();
    }
    assert_eq!(live.files.len(), 4);
    assert_eq!(server.join().unwrap().len(), 4);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn dash_live_duration_defaults_limits_and_invalid_inputs() {
    let xml = r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z"><Period><SegmentTemplate duration="2" media="$Number$.m4s"/><Representation id="v"/></Period></MPD>"#;
    let parsed = parse_mpd_at(xml, "https://cdn.test/live.mpd", 100.0).unwrap();
    assert_eq!(parsed.representations[0].media.len(), 30);
    assert!(parsed.representations[0].media[0].ends_with("/21.m4s"));
    let tiny = xml.replace("duration=\"2\"", "duration=\"1\" timescale=\"1000\"");
    assert_eq!(
        parse_mpd_at(&tiny, "https://cdn.test/live.mpd", 100.0)
            .unwrap()
            .representations[0]
            .media
            .len(),
        1200
    );
    let fraction = xml.replace("00:00:00Z", "00:00:00.500+00:00");
    assert!(parse_mpd_at(&fraction, "https://cdn.test/live.mpd", 2.4)
        .unwrap()
        .representations[0]
        .media
        .is_empty());
    for invalid in [
        xml.replace(" availabilityStartTime=\"1970-01-01T00:00:00Z\"", ""),
        xml.replace("1970-01-01T00:00:00Z", "bad-date"),
        xml.replace("duration=\"2\"", "duration=\"0\""),
        xml.replace("duration=\"2\"", "duration=\"2\" timescale=\"0\""),
        xml.replace("<Period>", "<Period/><Period>"),
    ] {
        assert!(parse_mpd_at(&invalid, "https://cdn.test/live.mpd", 100.0).is_err());
    }
}

#[test]
fn dash_live_duration_budget_is_shared_across_representations() {
    let representations = (0..17)
        .map(|id| format!("<Representation id=\"{id}\"/>"))
        .collect::<String>();
    let xml = format!(
        r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z"><Period><SegmentTemplate duration="1" timescale="1000" media="$RepresentationID$-$Number$.m4s"/>{representations}</Period></MPD>"#
    );
    assert!(parse_mpd_at(&xml, "https://cdn.test/live.mpd", 100.0)
        .unwrap_err()
        .contains("live segment budget"));
    assert!(parse_mpd_at(&xml, "https://cdn.test/live.mpd", 0.5).is_ok());
    assert!(parse_mpd_at(&xml, "https://cdn.test/live.mpd", 0.0).is_ok());
    let ladder = (0..5)
        .map(|id| format!("<Representation id=\"{id}\"/>"))
        .collect::<String>();
    let ladder = format!(
        r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" timeShiftBufferDepth="PT600S"><Period><SegmentTemplate duration="2" media="$RepresentationID$-$Number$.m4s"/>{ladder}</Period></MPD>"#
    );
    let parsed = parse_mpd_at(&ladder, "https://cdn.test/live.mpd", 1000.0).unwrap();
    assert_eq!(parsed.representations.len(), 5);
    assert!(parsed
        .representations
        .iter()
        .all(|track| track.media.len() == 300));
}

#[test]
fn static_dash_expansion_obeys_the_shared_url_budget() {
    let xml = r#"<MPD><Period duration="PT20S"><SegmentTemplate duration="1" media="$Number$.m4s"/><Representation id="v"/></Period></MPD>"#;
    assert!(
        parse_mpd_with_url_budget(xml, "https://cdn.test/main.mpd", 0.0, 128)
            .unwrap_err()
            .contains("URL byte budget")
    );
}

#[test]
fn dash_live_resolved_url_byte_budget_is_shared() {
    let xml = r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z"><Period><SegmentTemplate duration="1" media="$RepresentationID$-$Number$.m4s"/><Representation id="v"/><Representation id="a"/></Period></MPD>"#;
    let base = format!("https://cdn.test/{}/live.mpd", "x".repeat(1000));
    assert!(parse_mpd_with_url_budget(xml, &base, 3.0, 9000).is_ok());
    assert!(parse_mpd_with_url_budget(xml, &base, 3.0, 6000)
        .unwrap_err()
        .contains("URL byte budget"));
    assert!(parse_mpd_with_url_budget(xml, &base, 0.0, 3000).is_ok());
    let list = r#"<MPD type="dynamic"><Period><Representation id="v"><SegmentList><SegmentURL media="a.m4s"/><SegmentURL media="b.m4s"/></SegmentList></Representation></Period></MPD>"#;
    assert!(parse_mpd_with_url_budget(list, &base, 3.0, 3000)
        .unwrap_err()
        .contains("URL byte budget"));
    let timeline = r#"<MPD type="dynamic"><Period><SegmentTemplate media="$Number$.m4s"><SegmentTimeline><S d="1" r="5"/></SegmentTimeline></SegmentTemplate><Representation id="v"/></Period></MPD>"#;
    assert!(parse_mpd_with_url_budget(timeline, &base, 3.0, 5000)
        .unwrap_err()
        .contains("URL byte budget"));
}

#[test]
fn dash_live_periods_expire_only_with_an_explicit_buffer_depth() {
    let xml = r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z"><Period duration="PT10S"><SegmentTemplate duration="1" media="$Number$.m4s"/><Representation id="v"/></Period></MPD>"#;
    let unbounded = parse_mpd_at(xml, "https://cdn.test/live.mpd", 20.0).unwrap();
    assert!(unbounded.expired_periods.is_empty());
    assert_eq!(unbounded.representations[0].media.len(), 10);
    let bounded = xml.replace(
        "type=\"dynamic\"",
        "type=\"dynamic\" timeShiftBufferDepth=\"PT60S\"",
    );
    let expired = parse_mpd_at(&bounded, "https://cdn.test/live.mpd", 1000.0).unwrap();
    assert!(expired.expired_periods.contains(&0));
    assert!(expired.representations[0].media.is_empty());
    let future = parse_mpd_at(xml, "https://cdn.test/live.mpd", -1.0).unwrap();
    assert!(future.expired_periods.is_empty());
    assert!(future.representations[0].media.is_empty());
}

#[test]
fn dash_live_start_window_spans_periods_without_selecting_old_codecs() {
    let (url, server) = dash_status_server(vec![200, 200, 200, 200, 200, 200, 403]);
    let xml = format!(
        r#"<MPD type="dynamic" minimumUpdatePeriod="PT0.4S" availabilityStartTime="1970-01-01T00:00:00Z"><SegmentTemplate duration="10" media="{url}?id=$RepresentationID$&amp;n=$Number$"/><Period start="PT0S" duration="PT100S"><Representation id="old" mimeType="video/mp4" codecs="avc1"/></Period><Period start="PT100S" duration="PT100S"><Representation id="live" mimeType="video/mp4" codecs="hvc1"/></Period><Period start="PT200S"><Representation id="live" mimeType="video/mp4" codecs="hvc1"/></Period></MPD>"#
    );
    let manifest = parse_mpd_at(&xml, &url, 250.0).unwrap();
    assert!(manifest.expired_periods.is_empty());
    assert!(manifest.before_start_window_periods.contains(&0));
    assert!(manifest.representations[0].media.is_empty());
    assert_eq!(manifest.representations[1].media.len(), 1);
    assert_eq!(manifest.representations[1].media_durations, [10.0]);
    assert_eq!(manifest.representations[2].media.len(), 5);
    assert_eq!(manifest.representations[2].media_durations, [10.0; 5]);
    let root =
        std::env::temp_dir().join(format!("dash-presentation-window-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let result = download_live_dash(
        manifest,
        xml,
        &url,
        &HashMap::new(),
        "",
        &root,
        &control,
        0,
        0,
        "",
        false,
        "",
        0,
        &mut DashCheckpoint::load(&root),
    );
    assert!(result.unwrap_err().contains("HTTP 403"));
    for index in 0..6 {
        let suffix = if index == 1 { "-period" } else { "" };
        assert_eq!(
            fs::read(root.join(format!("seg-{index:04}{suffix}.m4s"))).unwrap(),
            b"ok"
        );
    }
    server.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn dash_live_slow_refresh_keeps_every_unrecorded_segment() {
    let files = (5..=20).map(|n| (format!("/{n}.m4s"), vec![n])).collect();
    let (base, server) = serve_dash_files(files, 16);
    let xml = r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z"><Period><SegmentTemplate duration="10" media="$Number$.m4s"/><Representation id="v"/></Period></MPD>"#;
    let root = std::env::temp_dir().join(format!("dash-slow-refresh-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let mut checkpoint = DashCheckpoint::load(&root);
    let mut live = LiveDashTrack::default();
    let other = LiveDashTrack::default();
    let mut cursors = Vec::new();
    for now in [100.0, 200.0] {
        let manifest = parse_mpd_for_recording(
            xml,
            &format!("{base}/live.mpd"),
            now,
            32 * 1024 * 1024,
            &cursors,
        )
        .unwrap();
        let track = &manifest.representations[0];
        live.append(
            track,
            false,
            "video",
            &root,
            &root,
            &HashMap::new(),
            "",
            &control,
            &mut checkpoint,
            None,
            &other,
        )
        .unwrap();
        remember_live_cursor(&mut cursors, &manifest.periods[0], track);
    }
    let bytes: Vec<_> = live
        .files
        .iter()
        .map(|path| fs::read(path).unwrap()[0])
        .collect();
    assert_eq!(bytes, (5..=20).collect::<Vec<_>>());
    assert_eq!(cursors[0].end, Some(200.0));
    let bounded = xml.replace(
        "type=\"dynamic\"",
        "type=\"dynamic\" timeShiftBufferDepth=\"PT60S\"",
    );
    let mut behind = cursors.clone();
    behind[0].end = Some(100.0);
    let bounded =
        parse_mpd_for_recording(&bounded, &base, 200.0, 32 * 1024 * 1024, &behind).unwrap();
    assert_eq!(bounded.representations[0].media.len(), 6);
    let empty = parse_mpd_for_recording(xml, &base, 200.0, 32 * 1024 * 1024, &cursors).unwrap();
    assert!(empty.representations[0].media.is_empty());
    assert!(
        parse_mpd_for_recording(xml, &base, 20_000.0, 32 * 1024 * 1024, &cursors)
            .unwrap_err()
            .contains("contiguous segment limit")
    );
    assert_eq!(server.join().unwrap().len(), 16);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn dash_live_av_offset_uses_known_first_presentation_times() {
    let mut video = LiveDashTrack::default();
    let mut audio = LiveDashTrack::default();
    assert_eq!(live_av_offset(&video, &audio), 0.0);
    video.first_presentation_start = Some(138.0);
    assert_eq!(live_av_offset(&video, &audio), 0.0);
    for (start, expected) in [(140.0, 2.0), (136.0, -2.0), (138.0, 0.0)] {
        audio.first_presentation_start = Some(start);
        assert_eq!(live_av_offset(&video, &audio), expected);
    }
}

#[test]
fn dash_live_clipped_av_boundaries_remain_aligned_across_periods() {
    let xml = r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z"><Period start="PT0S" duration="PT200S"><BaseURL>p0/</BaseURL><Representation id="v" mimeType="video/mp4"><SegmentTemplate duration="6" media="v-$Number$.m4s"/></Representation><Representation id="a" mimeType="audio/mp4"><SegmentTemplate duration="4" media="a-$Number$.m4s"/></Representation></Period><Period start="PT200S"><BaseURL>p1/</BaseURL><Representation id="v" mimeType="video/mp4"><SegmentTemplate duration="6" media="v-$Number$.m4s"/></Representation><Representation id="a" mimeType="audio/mp4"><SegmentTemplate duration="4" media="a-$Number$.m4s"/></Representation></Period></MPD>"#;
    let initial = parse_mpd_at(xml, "https://cdn.test/live.mpd", 200.0).unwrap();
    let later = parse_mpd_at(xml, "https://cdn.test/live.mpd", 212.0).unwrap();
    let tracks = initial.representations[..2]
        .iter()
        .chain(&later.representations[2..]);
    let files = tracks
        .clone()
        .flat_map(|track| track.media.iter())
        .map(|url| {
            (
                url.strip_prefix("https://cdn.test").unwrap().to_string(),
                b"data".to_vec(),
            )
        })
        .collect();
    let requests = tracks.map(|track| track.media.len()).sum();
    let (base, server) = serve_dash_files(files, requests);
    let root = std::env::temp_dir().join(format!("dash-av-boundaries-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let mut checkpoint = DashCheckpoint::load(&root);
    let mut video = LiveDashTrack::default();
    let mut audio = LiveDashTrack::default();
    for (manifest, period) in [(&initial, 0), (&later, 1)] {
        for source in manifest
            .representations
            .iter()
            .filter(|track| track.period == period)
        {
            let mut track = source.clone();
            for url in &mut track.media {
                *url = url.replace("https://cdn.test", &base);
            }
            let (current, other, dir, kind) = if is_video(&track) {
                (&mut video, &audio, root.clone(), "video")
            } else {
                (&mut audio, &video, root.join("audio"), "audio")
            };
            current
                .append(
                    &track,
                    period > 0,
                    kind,
                    &dir,
                    &root,
                    &HashMap::new(),
                    "",
                    &control,
                    &mut checkpoint,
                    None,
                    other,
                )
                .unwrap();
        }
        assert_eq!(video.first_presentation_start, Some(138.0));
        assert_eq!(audio.first_presentation_start, Some(140.0));
        assert_eq!(live_av_offset(&video, &audio), 2.0);
    }
    assert_eq!(server.join().unwrap().len(), requests);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn dash_live_slow_refresh_keeps_intermediate_and_new_periods() {
    let files = (0..3)
        .flat_map(|period| {
            let numbers = match period {
                0 => 5..=10,
                1 => 1..=10,
                _ => 1..=5,
            };
            numbers.map(move |number| {
                (
                    format!("/p{period}/{number}.m4s"),
                    vec![(period * 10 + number - 1) as u8],
                )
            })
        })
        .collect();
    let (base, server) = serve_dash_files(files, 21);
    let xml = r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z"><SegmentTemplate duration="10" media="$Number$.m4s"/><Period start="PT0S" duration="PT100S"><BaseURL>p0/</BaseURL><Representation id="v" mimeType="video/mp4"/></Period><Period start="PT100S" duration="PT100S"><BaseURL>p1/</BaseURL><Representation id="v" mimeType="video/mp4"/></Period><Period start="PT200S"><BaseURL>p2/</BaseURL><Representation id="v" mimeType="video/mp4"/></Period></MPD>"#;
    let root =
        std::env::temp_dir().join(format!("dash-slow-period-refresh-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let mut checkpoint = DashCheckpoint::load(&root);
    let mut live = LiveDashTrack::default();
    let other = LiveDashTrack::default();
    let mut cursors = Vec::new();
    let initial = parse_mpd_at(xml, &format!("{base}/live.mpd"), 100.0).unwrap();
    let track = &initial.representations[0];
    live.append(
        track,
        false,
        "video",
        &root,
        &root,
        &HashMap::new(),
        "",
        &control,
        &mut checkpoint,
        None,
        &other,
    )
    .unwrap();
    remember_live_cursor(&mut cursors, &initial.periods[0], track);
    let next = parse_mpd_for_recording(
        xml,
        &format!("{base}/live.mpd"),
        250.0,
        32 * 1024 * 1024,
        &cursors,
    )
    .unwrap();
    assert!(next.representations[0].media.is_empty());
    assert_eq!(next.representations[1].media.len(), 10);
    assert_eq!(next.representations[2].media.len(), 5);
    assert!(!next.before_start_window_periods.contains(&1));
    let bounded = xml.replace(
        "type=\"dynamic\"",
        "type=\"dynamic\" timeShiftBufferDepth=\"PT60S\"",
    );
    let bounded =
        parse_mpd_for_recording(&bounded, &base, 250.0, 32 * 1024 * 1024, &cursors).unwrap();
    assert!(bounded.expired_periods.contains(&0));
    assert_eq!(bounded.representations[1].media.len(), 1);
    assert_eq!(bounded.representations[2].media.len(), 5);
    for track in &next.representations[1..] {
        live.append(
            track,
            true,
            "video",
            &root,
            &root,
            &HashMap::new(),
            "",
            &control,
            &mut checkpoint,
            None,
            &other,
        )
        .unwrap();
    }
    let bytes: Vec<_> = live
        .files
        .iter()
        .map(|path| fs::read(path).unwrap()[0])
        .collect();
    assert_eq!(bytes, (4..25).collect::<Vec<_>>());
    let oversized = xml.replace("duration=\"10\"", "duration=\"1\" timescale=\"100\"");
    assert!(
        parse_mpd_for_recording(&oversized, &base, 250.0, 32 * 1024 * 1024, &cursors)
            .unwrap_err()
            .contains("contiguous segment limit")
    );
    assert_eq!(server.join().unwrap().len(), 21);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn dash_live_static_transition_does_not_append_older_segments() {
    let files = (1..=5).map(|n| (format!("/{n}.m4s"), vec![n])).collect();
    let (base, server) = serve_dash_files(files, 8);
    let root = std::env::temp_dir().join(format!("dash-static-transition-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let mut live = LiveDashTrack::default();
    let other = LiveDashTrack::default();
    let mut checkpoint = DashCheckpoint::load(&root);
    let dynamic = r#"<MPD type="dynamic"><Period><Representation id="v"><SegmentTemplate media="$Number$.m4s" startNumber="3"><SegmentTimeline><S d="1" r="1"/></SegmentTimeline></SegmentTemplate></Representation></Period></MPD>"#;
    let ended = r#"<MPD type="static" mediaPresentationDuration="PT5S"><Period><Representation id="v"><SegmentTemplate duration="1" media="$Number$.m4s"/></Representation></Period></MPD>"#;
    for (xml, next_period) in [
        (dynamic, false),
        (ended, false),
        (ended, false),
        (ended, true),
    ] {
        let parsed = parse_mpd(xml, &format!("{base}/live.mpd")).unwrap();
        live.append(
            &parsed.representations[0],
            next_period,
            "video",
            &root,
            &root,
            &HashMap::new(),
            "",
            &control,
            &mut checkpoint,
            None,
            &other,
        )
        .unwrap();
    }
    let bytes: Vec<_> = live
        .files
        .iter()
        .map(|path| fs::read(path).unwrap()[0])
        .collect();
    assert_eq!(bytes, [3, 4, 5, 1, 2, 3, 4, 5]);
    assert_eq!(server.join().unwrap().len(), 8);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn dash_segment_list_inherits_attributes_and_nearest_children() {
    let xml = r#"<MPD><Period><SegmentList timescale="10" duration="20" presentationTimeOffset="5" startNumber="9"><Initialization sourceURL="parent.mp4"/><SegmentURL media="parent.m4s"/></SegmentList><AdaptationSet><SegmentList duration="30"/><Representation id="v"><SegmentList startNumber="10"/></Representation><Representation id="a"><SegmentList duration="40"><Initialization sourceURL="child.mp4"/><SegmentURL media="child1.m4s"/><SegmentURL media="child2.m4s"/></SegmentList></Representation></AdaptationSet></Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/live.mpd").unwrap();
    let video = &parsed.representations[0];
    assert_eq!(video.init.as_deref(), Some("https://cdn.test/parent.mp4"));
    assert_eq!(video.media, ["https://cdn.test/parent.m4s"]);
    assert_eq!(video.media_durations, [3.0]);
    let audio = &parsed.representations[1];
    assert_eq!(audio.init.as_deref(), Some("https://cdn.test/child.mp4"));
    assert_eq!(
        audio.media,
        ["https://cdn.test/child1.m4s", "https://cdn.test/child2.m4s"]
    );
    assert_eq!(audio.media_durations, [4.0, 4.0]);
    assert!(parse_mpd(
        &xml.replace("timescale=\"10\"", "timescale=\"0\""),
        "https://cdn.test/live.mpd"
    )
    .is_err());
    let empty = r#"<MPD><Period><SegmentList duration="2"/><Representation><SegmentList/></Representation></Period></MPD>"#;
    assert!(parse_mpd(empty, "https://cdn.test/live.mpd")
        .unwrap()
        .representations[0]
        .media
        .is_empty());
}

fn dash_status_server(statuses: Vec<u16>) -> (String, std::thread::JoinHandle<()>) {
    dash_response_server(
        statuses
            .into_iter()
            .map(|status| (status, b"ok".to_vec()))
            .collect(),
    )
}

fn dash_response_server(responses: Vec<(u16, Vec<u8>)>) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/live.mpd", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        for (status, body) in responses {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            write!(
                socket,
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            socket.write_all(&body).unwrap();
        }
    });
    (url, server)
}

#[test]
fn dash_live_refresh_appends_tracks_independently() {
    for video_advances in [true, false] {
        let initial = r#"<MPD type="dynamic" minimumUpdatePeriod="PT0.4S"><Period><Representation id="v" mimeType="video/mp4"><SegmentList duration="1"><SegmentURL media="v1.m4s"/></SegmentList></Representation><Representation id="a" mimeType="audio/mp4"><SegmentList duration="1"><SegmentURL media="a1.m4s"/></SegmentList></Representation></Period></MPD>"#;
        let next = if video_advances {
            initial
                .replace("v1.m4s", "v2.m4s")
                .replace("<SegmentURL media=\"a1.m4s\"/>", "")
        } else {
            initial
                .replace("a1.m4s", "a2.m4s")
                .replace("<SegmentURL media=\"v1.m4s\"/>", "")
        };
        let (url, server) = dash_response_server(vec![
            (200, b"video".to_vec()),
            (200, b"audio".to_vec()),
            (200, next.into_bytes()),
            (200, b"new".to_vec()),
            (403, vec![]),
        ]);
        let root = std::env::temp_dir().join(format!(
            "dash-independent-refresh-{}-{video_advances}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        let control = root.join("control");
        fs::write(&control, "run").unwrap();
        let result = download_live_dash(
            parse_mpd(initial, &url).unwrap(),
            initial.into(),
            &url,
            &HashMap::new(),
            "",
            &root,
            &control,
            0,
            0,
            "",
            false,
            "",
            0,
            &mut DashCheckpoint::load(&root),
        );
        assert!(result.unwrap_err().contains("HTTP 403"));
        let dir = if video_advances {
            root.clone()
        } else {
            root.join("audio")
        };
        assert_eq!(fs::read(dir.join("seg-0001.m4s")).unwrap(), b"new");
        let other = if video_advances {
            root.join("audio")
        } else {
            root.clone()
        };
        assert!(!other.join("seg-0001.m4s").exists());
        server.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn dash_live_unknown_audio_end_does_not_finish_the_period() {
    let initial = r#"<MPD type="dynamic" minimumUpdatePeriod="PT0.4S" availabilityStartTime="1970-01-01T00:00:00Z"><Period start="PT0S" duration="PT1S"><Representation id="v" mimeType="video/mp4"><SegmentTemplate duration="1" media="v$Number$.m4s"/></Representation><Representation id="a" mimeType="audio/mp4"><SegmentList duration="1"><SegmentURL media="a1.m4s"/></SegmentList></Representation></Period></MPD>"#;
    let next = initial.replace(
        "<SegmentURL media=\"a1.m4s\"/>",
        "<SegmentURL media=\"a1.m4s\"/><SegmentURL media=\"a2.m4s\"/>",
    );
    let (url, server) = dash_response_server(vec![
        (200, b"video".to_vec()),
        (200, b"audio".to_vec()),
        (200, next.into_bytes()),
        (200, b"tail".to_vec()),
        (403, vec![]),
    ]);
    let manifest = parse_mpd_at(initial, &url, 1.0).unwrap();
    let video = &manifest.representations[0];
    let audio = &manifest.representations[1];
    assert_eq!(video.live_end, Some(1.0));
    assert_eq!(audio.live_end, None);
    let mut cursors = Vec::new();
    remember_live_cursor(&mut cursors, &manifest.periods[0], video);
    remember_live_cursor(&mut cursors, &manifest.periods[0], audio);
    assert_eq!(cursors[0].end, Some(1.0));
    assert_eq!(cursors[1].end, None);
    let root = std::env::temp_dir().join(format!("dash-unknown-audio-end-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let result = download_live_dash(
        manifest,
        initial.into(),
        &url,
        &HashMap::new(),
        "",
        &root,
        &control,
        0,
        0,
        "",
        false,
        "",
        0,
        &mut DashCheckpoint::load(&root),
    );
    assert!(result.unwrap_err().contains("HTTP 403"));
    assert_eq!(fs::read(root.join("audio/seg-0001.m4s")).unwrap(), b"tail");
    assert!(!root.join("seg-0001.m4s").exists());
    server.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn dash_live_unchanged_track_without_init_is_not_appended() {
    for empty in [true, false] {
        let initial = r#"<MPD type="dynamic" minimumUpdatePeriod="PT0.4S"><Period><Representation id="v" mimeType="video/mp4"><SegmentList duration="1"><Initialization sourceURL="vi.mp4"/><SegmentURL media="v1.m4s"/></SegmentList></Representation><Representation id="a" mimeType="audio/mp4"><SegmentList duration="1"><Initialization sourceURL="ai.mp4"/><SegmentURL media="a1.m4s"/></SegmentList></Representation></Period></MPD>"#;
        let mut next = initial
            .replace("v1.m4s", "v2.m4s")
            .replace("<Initialization sourceURL=\"ai.mp4\"/>", "");
        if empty {
            next = next.replace("<SegmentURL media=\"a1.m4s\"/>", "");
        }
        let (url, server) = dash_response_server(vec![
            (200, b"vi".to_vec()),
            (200, b"video".to_vec()),
            (200, b"ai".to_vec()),
            (200, b"audio".to_vec()),
            (200, next.into_bytes()),
            (200, b"new".to_vec()),
            (403, vec![]),
        ]);
        let root = std::env::temp_dir().join(format!(
            "dash-no-media-no-init-{}-{empty}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        let control = root.join("control");
        fs::write(&control, "run").unwrap();
        let result = download_live_dash(
            parse_mpd(initial, &url).unwrap(),
            initial.into(),
            &url,
            &HashMap::new(),
            "",
            &root,
            &control,
            0,
            0,
            "",
            false,
            "",
            0,
            &mut DashCheckpoint::load(&root),
        );
        assert!(result.unwrap_err().contains("HTTP 403"));
        assert_eq!(fs::read(root.join("seg-0002.m4s")).unwrap(), b"new");
        assert_eq!(fs::read(root.join("audio/init.mp4")).unwrap(), b"ai");
        assert!(!root.join("audio/seg-0002.m4s").exists());
        server.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn dash_live_track_cursors_do_not_hold_video_behind_unknown_audio() {
    let xml = r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" timeShiftBufferDepth="PT10000S"><Period><Representation id="v" mimeType="video/mp4"><SegmentTemplate duration="1" media="v$Number$.m4s"/></Representation><Representation id="a" mimeType="audio/mp4"><SegmentList duration="1"><SegmentURL media="a1.m4s"/></SegmentList></Representation></Period></MPD>"#;
    let initial = parse_mpd_at(xml, "https://cdn.test/live.mpd", 1200.0).unwrap();
    let mut cursors = Vec::new();
    for track in &initial.representations {
        remember_live_cursor(&mut cursors, &initial.periods[0], track);
    }
    let next = parse_mpd_for_recording(
        xml,
        "https://cdn.test/live.mpd",
        1201.0,
        32 * 1024 * 1024,
        &cursors,
    )
    .unwrap();
    assert_eq!(
        next.representations[0].media,
        ["https://cdn.test/v1201.m4s"]
    );
    assert_eq!(next.representations[1].media, ["https://cdn.test/a1.m4s"]);
    remember_live_cursor(&mut cursors, &next.periods[0], &next.representations[0]);
    let empty = parse_mpd_for_recording(
        xml,
        "https://cdn.test/live.mpd",
        1201.0,
        32 * 1024 * 1024,
        &cursors,
    )
    .unwrap();
    assert!(empty.representations[0].media.is_empty());
    assert_eq!(cursors[0].end, Some(1201.0));
    assert_eq!(cursors[1].end, None);
    let mut audio = LiveDashTrack::default();
    audio.seen.insert(("https://cdn.test/a1.m4s".into(), None));
    assert!(audio
        .seen
        .contains(&(next.representations[1].media[0].clone(), None)));
    assert!(parse_mpd_for_recording(
        xml,
        "https://cdn.test/live.mpd",
        2500.0,
        32 * 1024 * 1024,
        &cursors
    )
    .unwrap_err()
    .contains("contiguous segment limit"));
}

#[test]
fn dash_live_refresh_retries_or_fails_instead_of_succeeding() {
    let root = std::env::temp_dir().join(format!("dash-refresh-status-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    for statuses in [
        vec![408, 429, 599, 200],
        vec![503; 4],
        vec![401],
        vec![403],
        vec![404],
        vec![400],
    ] {
        let success = statuses.last() == Some(&200);
        let last = *statuses.last().unwrap();
        let (url, server) = dash_status_server(statuses);
        let result = refresh_live_manifest(
            &url,
            &HashMap::new(),
            "",
            &control,
            RetryPolicy::exponential(std::time::Duration::from_millis(250), 3),
        );
        if success {
            assert_eq!(result.unwrap(), Some((b"ok".to_vec(), url)));
        } else {
            assert!(result.unwrap_err().contains(&format!("HTTP {last}")));
        }
        server.join().unwrap();
    }
    fs::write(&control, "pause").unwrap();
    assert_eq!(
        refresh_live_manifest(
            "http://127.0.0.1:1",
            &HashMap::new(),
            "",
            &control,
            RetryPolicy::exponential(std::time::Duration::from_millis(250), 3)
        )
        .unwrap_err(),
        "paused"
    );
    fs::write(&control, "finish").unwrap();
    assert_eq!(
        refresh_live_manifest(
            "http://127.0.0.1:1",
            &HashMap::new(),
            "",
            &control,
            RetryPolicy::exponential(std::time::Duration::from_millis(250), 3)
        )
        .unwrap(),
        None
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn dash_live_recording_does_not_publish_success_after_refresh_failure() {
    let (url, server) = dash_status_server(vec![200, 403]);
    let xml = format!(
        r#"<MPD type="dynamic" minimumUpdatePeriod="PT0.4S"><Period><Representation id="v" mimeType="video/mp4"><SegmentList duration="1"><SegmentURL media="{url}"/></SegmentList></Representation></Period></MPD>"#
    );
    let manifest = parse_mpd(&xml, &url).unwrap();
    let root =
        std::env::temp_dir().join(format!("dash-live-refresh-failure-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let result = download_live_dash(
        manifest,
        xml,
        &url,
        &HashMap::new(),
        "",
        &root,
        &control,
        0,
        0,
        "",
        false,
        "",
        0,
        &mut DashCheckpoint::load(&root),
    );
    assert!(result.unwrap_err().contains("HTTP 403"));
    assert_eq!(fs::read(root.join("seg-0000.m4s")).unwrap(), b"ok");
    assert!(!root.join("merged.mp4").exists());
    server.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn dash_live_recording_skips_expired_but_waits_for_future_periods() {
    let (url, server) = dash_status_server(vec![200, 403]);
    let xml = format!(
        r#"<MPD type="dynamic" minimumUpdatePeriod="PT0.4S" availabilityStartTime="1970-01-01T00:00:00Z" timeShiftBufferDepth="PT1S"><SegmentTemplate duration="1" media="{url}?n=$Number$"/><Period start="PT0S" duration="PT2S"><Representation id="v" mimeType="video/mp4"/></Period><Period start="PT2S"><Representation id="v" mimeType="video/mp4"/></Period></MPD>"#
    );
    let manifest = parse_mpd_at(&xml, &url, 4.0).unwrap();
    assert!(manifest.expired_periods.contains(&0));
    assert!(manifest.representations[0].media.is_empty());
    assert_eq!(manifest.representations[1].media.len(), 1);
    let future = parse_mpd_at(&xml, &url, 1.0).unwrap();
    assert!(!future.expired_periods.contains(&1));
    assert!(future.representations[1].media.is_empty());
    let root = std::env::temp_dir().join(format!("dash-expired-period-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let result = download_live_dash(
        manifest,
        xml,
        &url,
        &HashMap::new(),
        "",
        &root,
        &control,
        0,
        0,
        "",
        false,
        "",
        0,
        &mut DashCheckpoint::load(&root),
    );
    assert!(result.unwrap_err().contains("HTTP 403"));
    assert_eq!(fs::read(root.join("seg-0000.m4s")).unwrap(), b"ok");
    server.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn dash_identity_skips_matching_and_rejects_mismatch() {
    let dir = std::env::temp_dir().join(format!("dash-vod-id-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dest = dir.join("seg-0001.m4s");
    std::fs::write(&dest, b"ABC").unwrap();
    let identity = dash_file_identity(
        "video",
        "1",
        "v",
        "https://cdn.test/1.m4s?token=old",
        None,
        "video/mp4",
    );
    let legacy = crate::crypto_lite::sha256_hex(
        serde_json::json!({
            "kind": "video", "mime": "video/mp4", "representation": "v",
            "slot": "1", "url": "/1.m4s"
        })
        .to_string()
        .as_bytes(),
    );
    std::fs::write(
        dir.join("dash_vod_segments.json"),
        serde_json::json!({
            "version": 1,
            "files": {
                "seg-0001.m4s": {"identity": identity, "size": 3},
                "legacy.m4s": {"identity": legacy, "size": 3}
            }
        })
        .to_string(),
    )
    .unwrap();
    let vod = DashCheckpoint::load(&dir);
    assert!(vod.can_reuse("seg-0001.m4s", &identity, 3));
    assert!(!vod.can_reuse("legacy.m4s", &identity, 3));
    for url in [
        "https://cdn.test/1.m4s?token=new",
        "HTTPS://CDN.TEST:443/1.m4s?token=new",
    ] {
        let refreshed = dash_file_identity("video", "1", "v", url, None, "video/mp4");
        assert!(vod.can_reuse("seg-0001.m4s", &refreshed, 3), "{url}");
    }
    for url in [
        "https://other.test/1.m4s?token=new",
        "http://cdn.test/1.m4s?token=new",
        "https://cdn.test:8443/1.m4s?token=new",
    ] {
        let refreshed = dash_file_identity("video", "1", "v", url, None, "video/mp4");
        assert!(!vod.can_reuse("seg-0001.m4s", &refreshed, 3), "{url}");
        assert!(!vod.can_reuse("legacy.m4s", &refreshed, 3), "{url}");
    }
    let other = dash_file_identity(
        "video",
        "1",
        "v",
        "https://cdn.test/2.m4s",
        None,
        "video/mp4",
    );
    assert!(!vod.can_reuse("seg-0001.m4s", &other, 3));
    assert_eq!(
        dash_file_identity(
            "video",
            "1",
            "v",
            "https://cdn.test/1.m4s?token=old",
            None,
            "video/mp4"
        ),
        dash_file_identity(
            "video",
            "1",
            "v",
            "https://cdn.test/1.m4s?token=new",
            None,
            "video/mp4"
        ),
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn collects_webvtt_subtitle_tracks_without_calling_them_video() {
    let xml = r#"<MPD type="static"><Period>
<AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="800000" height="720"><SegmentURL media="v.m4s"/></Representation></AdaptationSet>
<AdaptationSet mimeType="text/vtt" lang="en" label="English"><Representation id="sub"><SegmentURL media="en-0.vtt"/><SegmentURL media="en-1.vtt"/></Representation></AdaptationSet>
<AdaptationSet contentType="audio"><Representation id="a" bandwidth="128000"><SegmentURL media="a.m4s"/></Representation></AdaptationSet>
</Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/manifest.mpd").unwrap();
    let subs = select_subtitles(&parsed.representations);
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].lang, "en");
    assert_eq!(subs[0].label, "English");
    assert_eq!(subs[0].mime, "text/vtt");
    assert_eq!(
        subs[0].media,
        vec![
            "https://cdn.test/en-0.vtt".to_string(),
            "https://cdn.test/en-1.vtt".to_string()
        ]
    );
    assert_eq!(
        select_video(&parsed.representations, 0, 0, "").unwrap().id,
        "v"
    );
    assert_eq!(select_audio(&parsed.representations, "").unwrap().id, "a");
    assert_eq!(representation_choices(&parsed).len(), 1);
}

#[test]
fn live_subtitle_urls_accumulate_across_mpd_refreshes() {
    let mut subs = Vec::new();
    merge_sub_track(
        &mut subs,
        &Representation {
            id: "sub".into(),
            bandwidth: 0,
            height: 0,
            mime: "text/vtt".into(),
            lang: "en".into(),
            codecs: String::new(),
            content_type: "text".into(),
            label: "English".into(),
            base_url: String::new(),
            media_template: None,
            init: None,
            init_range: None,
            index_range: None,
            media: vec!["https://cdn.test/en-0.vtt".into()],
            media_ranges: vec![None],
            media_durations: vec![4.0],
            media_presentation_starts: Vec::new(),
            live_end: None,
            period: 0,
            init_markers: Vec::new(),
            period_markers: Vec::new(),
            whole_file: false,
        },
    );
    merge_sub_track(
        &mut subs,
        &Representation {
            id: "sub".into(),
            bandwidth: 0,
            height: 0,
            mime: "text/vtt".into(),
            lang: "en".into(),
            codecs: String::new(),
            content_type: "text".into(),
            label: "English".into(),
            base_url: String::new(),
            media_template: None,
            init: None,
            init_range: None,
            index_range: None,
            media: vec!["https://cdn.test/en-1.vtt".into()],
            media_ranges: vec![None],
            media_durations: vec![4.0],
            media_presentation_starts: Vec::new(),
            live_end: None,
            period: 0,
            init_markers: Vec::new(),
            period_markers: Vec::new(),
            whole_file: false,
        },
    );
    assert_eq!(subs.len(), 1);
    assert_eq!(
        subs[0].media,
        vec![
            "https://cdn.test/en-0.vtt".to_string(),
            "https://cdn.test/en-1.vtt".to_string()
        ]
    );
}

#[test]
fn audio_only_dash_is_selectable() {
    let xml = r#"<MPD type="static"><Period><AdaptationSet mimeType="audio/mp4"><Representation id="a" bandwidth="192000"><SegmentURL media="a.m4s"/></Representation></AdaptationSet></Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/audio.mpd").unwrap();
    assert!(select_video(&parsed.representations, 0, 0, "").is_none());
    assert_eq!(select_audio(&parsed.representations, "").unwrap().id, "a");
    let xml = r#"<MPD type="static"><Period><AdaptationSet mimeType="audio/mp4"><Representation id="en" bandwidth="128000" lang="en"><SegmentURL media="en.m4s"/></Representation><Representation id="ja" bandwidth="192000" lang="ja"><SegmentURL media="ja.m4s"/></Representation></AdaptationSet></Period></MPD>"#;
    let parsed = parse_mpd(xml, "https://cdn.test/audio.mpd").unwrap();
    let choices = audio_choices(&parsed);
    assert_eq!(choices.len(), 2);
    assert!(choices.iter().all(|item| item.kind == "audio"));
    assert_eq!(
        select_audio(&parsed.representations, "ja").unwrap().id,
        "ja"
    );
}

#[test]
fn live_dash_pause_reports_unsaved_state() {
    let root = std::env::temp_dir().join(format!("dash-save-error-{}", std::process::id()));
    fs::create_dir_all(live_dash_state_path(&root)).unwrap();
    let control = root.join("control");
    fs::write(&control, "pause").unwrap();
    let url = "https://cdn.test/live.mpd";
    let xml = r#"<MPD mediaPresentationDuration="PT1S"><Period><Representation id="v" mimeType="video/mp4"><BaseURL>v.m4s</BaseURL></Representation></Period></MPD>"#;
    let result = download_live_dash(
        parse_mpd(xml, url).unwrap(),
        xml.into(),
        url,
        &HashMap::new(),
        "",
        &root,
        &control,
        0,
        0,
        "",
        false,
        "",
        0,
        &mut DashCheckpoint::load(&root),
    );
    assert!(result.unwrap_err().contains("断点保存失败"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn live_dash_finish_restores_webm_audio_and_muxes_both_tracks() {
    let ffmpeg = crate::media::merge::locate_ffmpeg().expect("configure HLS_FFMPEG");
    let root = std::env::temp_dir().join(format!("dash-live-webm-{}", std::process::id()));
    fs::create_dir_all(root.join("audio")).unwrap();
    let video = root.join("video.m4s");
    let audio = root.join("audio/audio.webm");
    let generated = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=s=64x48:d=0.4",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=0.4",
            "-map",
            "0:v",
            "-c:v",
            "mpeg4",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
            "-f",
            "mp4",
        ])
        .arg(&video)
        .args(["-map", "1:a", "-c:a", "libopus"])
        .arg(&audio)
        .status()
        .unwrap();
    assert!(generated.success());
    // 按清单时长计，第一段到达上限，禁止再取第二段或刷新动态清单。
    let limited = root.join("limited");
    let xml = r#"<MPD type="dynamic"><Period><Representation id="v" mimeType="video/mp4"><SegmentList duration="60"><SegmentURL media="v1.m4s"/><SegmentURL media="v2.m4s"/></SegmentList></Representation></Period></MPD>"#;
    let (url, server) = dash_response_server(vec![
        (200, xml.as_bytes().to_vec()),
        (200, fs::read(&video).unwrap()),
    ]);
    fs::create_dir_all(&limited).unwrap();
    let control = limited.join("control");
    fs::write(&control, "run").unwrap();
    let capped = download_dash_selected(
        &url,
        &HashMap::new(),
        "",
        &limited,
        &control,
        0,
        0,
        "",
        false,
        "",
        1,
        1,
    )
    .unwrap();
    server.join().unwrap();
    assert!(capped.is_file());
    assert!(!limited.join("seg-0001.m4s").exists());

    // 主轨刚到上限时音频失败。恢复时清单已转为静态，且音频略短于视频。
    // 只补齐原 Period 的音频，不能继续录制下一 Period，也不能发布无声视频。
    let resumed = root.join("resumed");
    fs::create_dir_all(&resumed).unwrap();
    let control = resumed.join("control");
    fs::write(&control, "run").unwrap();
    let xml = r#"<MPD type="dynamic">
        <Period id="p0" start="PT0S">
            <Representation id="v" mimeType="video/mp4"><SegmentList duration="60"><SegmentURL media="v1.m4s"/></SegmentList></Representation>
            <Representation id="a" mimeType="audio/webm"><SegmentList duration="59"><SegmentURL media="a1.webm"/></SegmentList></Representation>
        </Period>
        <Period id="p1" start="PT60S">
            <Representation id="v" mimeType="video/mp4"><SegmentList duration="60"><SegmentURL media="v2.m4s"/></SegmentList></Representation>
            <Representation id="a" mimeType="audio/webm"><SegmentList duration="60"><SegmentURL media="a2.webm"/></SegmentList></Representation>
        </Period>
    </MPD>"#;
    let (url, server) = dash_response_server(vec![
        (200, xml.as_bytes().to_vec()),
        (200, fs::read(&video).unwrap()),
        (403, vec![]),
        (200, xml.replace("dynamic", "static").into_bytes()),
        (200, fs::read(&audio).unwrap()),
    ]);
    let record = || {
        download_dash_selected(
            &url,
            &HashMap::new(),
            "",
            &resumed,
            &control,
            0,
            0,
            "",
            false,
            "",
            1,
            1,
        )
    };
    // 直播允许跳过单个不可用分片，但达到时限时不能把完全缺失的音轨当作成功。
    let error = record().unwrap_err();
    assert!(error.contains("未获取到选定音轨"), "{error}");
    let output = record().unwrap();
    assert_eq!(output, resumed.join("muxed.mkv"));
    server.join().unwrap();
    assert!(Command::new(&ffmpeg)
        .args(["-v", "error", "-xerror", "-i"])
        .arg(output)
        .args(["-map", "0:v", "-map", "0:a", "-f", "null", "-"])
        .status()
        .unwrap()
        .success());

    let track = |file| LiveDashTrack {
        files: vec![file],
        durations: vec![0.4],
        ..Default::default()
    };
    let url = "https://cdn.test/live.mpd";
    let xml = r#"<MPD mediaPresentationDuration="PT1S"><Period><Representation id="v" mimeType="video/mp4"><BaseURL>video.m4s</BaseURL></Representation><Representation id="a" mimeType="audio/webm"><BaseURL>audio.webm</BaseURL></Representation></Period></MPD>"#;
    let manifest = parse_mpd(xml, url).unwrap();
    let choices = Some((
        manifest.representations[0].clone(),
        Some(manifest.representations[1].clone()),
    ));
    save_live_dash_state(
        &root,
        &None,
        &None,
        &None,
        &[],
        &choices,
        (&track(video), &track(audio)),
        &[],
    )
    .unwrap();
    let control = root.join("control");
    fs::write(&control, "finish").unwrap();
    let output = download_live_dash(
        manifest,
        xml.into(),
        url,
        &HashMap::new(),
        "",
        &root,
        &control,
        0,
        0,
        "",
        false,
        "",
        0,
        &mut DashCheckpoint::load(&root),
    )
    .unwrap();
    assert_eq!(output, root.join("muxed.mkv"));
    assert!(Command::new(ffmpeg)
        .args(["-v", "error", "-xerror", "-i"])
        .arg(output)
        .args(["-map", "0:v", "-map", "0:a", "-f", "null", "-"])
        .status()
        .unwrap()
        .success());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn live_dash_state_persists_resumes_and_merge_sub_track_dedups_changes() {
    let dir = std::env::temp_dir().join(format!("hls-live-dash-state-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let audio_dir = dir.join("audio");
    fs::create_dir_all(&audio_dir).unwrap();
    let init = dir.join("init.mp4");
    let seg1 = dir.join("seg-0001.m4s");
    fs::write(&init, b"init-bytes").unwrap();
    fs::write(&seg1, b"seg1-bytes").unwrap();
    let mut primary = LiveDashTrack::default();
    primary.files.push(init);
    primary.files.push(seg1);
    primary.durations.push(4.0);
    primary
        .seen
        .insert(("https://cdn.test/seg-1.m4s".into(), None));
    primary.init = Some(("https://cdn.test/init.mp4".into(), None));
    primary.bytes = 20;
    let audio = LiveDashTrack::default();
    let active = Some(DashPeriod {
        id: Some("p0".into()),
        start: Some(0.0),
    });
    let choice = Representation {
        id: "v0".into(),
        mime: "video/mp4".into(),
        codecs: "avc1".into(),
        ..Default::default()
    };
    let mut subs = Vec::new();
    let sub = Representation {
        id: "s0".into(),
        mime: "text/vtt".into(),
        lang: "en".into(),
        media: vec!["https://cdn.test/sub-0.vtt".into()],
        media_ranges: vec![None],
        media_durations: vec![4.0],
        ..Default::default()
    };
    assert!(merge_sub_track(&mut subs, &sub));
    assert!(
        !merge_sub_track(&mut subs, &sub),
        "re-merging identical live subtitle segments must report unchanged"
    );
    save_live_dash_state(
        &dir,
        &active,
        &None,
        &active,
        &[],
        &Some((choice, None)),
        (&primary, &audio),
        &subs,
    )
    .unwrap();
    let (loaded_active, loaded_audio_active, _, _, loaded_choices, loaded_primary, _, loaded_subs) =
        load_live_dash_state(&dir, &audio_dir).expect("saved live DASH state must reload");
    assert_eq!(loaded_active, active);
    assert_eq!(loaded_audio_active, None);
    assert_eq!(loaded_primary.files.len(), 2);
    assert!(loaded_primary.resumed_gap);
    assert_eq!(loaded_choices.unwrap().0.id, "v0");
    assert_eq!(loaded_subs.len(), 1);
    assert_eq!(loaded_subs[0].media, vec!["https://cdn.test/sub-0.vtt"]);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn dash_vod_segment_retries_transient_503_and_completes_cleanly() {
    let root = std::env::temp_dir().join(format!("dash-vod-retry-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();

    // 2x 503 followed by 200 succeeds on the 3rd attempt.
    let (url, server) = dash_status_server(vec![503, 503, 200]);
    let track = Representation {
        id: "v0".into(),
        mime: "video/mp4".into(),
        media: vec![url],
        media_ranges: vec![None],
        media_durations: vec![4.0],
        ..Default::default()
    };
    let mut vod = DashCheckpoint::load(&root);
    let (files, _) = download_dash_primary(
        &track,
        true,
        &root,
        &HashMap::new(),
        "",
        &control,
        &mut vod,
        None,
        1,
        1,
    )
    .unwrap();
    server.join().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(fs::read(&files[0]).unwrap(), b"ok");

    // 404 is non-retryable and fails immediately after a single request.
    let fail_dir = root.join("fail-404");
    fs::create_dir_all(&fail_dir).unwrap();
    let (url_404, server_404) = dash_status_server(vec![404]);
    let track_404 = Representation {
        id: "v0".into(),
        mime: "video/mp4".into(),
        media: vec![url_404],
        media_ranges: vec![None],
        media_durations: vec![4.0],
        ..Default::default()
    };
    let mut vod_404 = DashCheckpoint::load(&fail_dir);
    let err = download_dash_primary(
        &track_404,
        true,
        &fail_dir,
        &HashMap::new(),
        "",
        &control,
        &mut vod_404,
        None,
        1,
        1,
    )
    .unwrap_err();
    server_404.join().unwrap();
    assert!(err.contains("404"), "{err}");
    assert!(
        !err.contains("已重试"),
        "404 must fail immediately without retry: {err}"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn dash_vod_resume_progress_includes_reused_segments_without_re_fetching() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let root = std::env::temp_dir().join(format!("dash-vod-resume-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&requests);
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 1024];
        let n = stream.read(&mut buf).unwrap();
        let req = String::from_utf8_lossy(&buf[..n]).into_owned();
        assert!(
            req.starts_with("GET /seg-2.m4s "),
            "only missing segment may be fetched: {req}"
        );
        counter.fetch_add(1, Ordering::SeqCst);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nseg2!")
            .unwrap();
    });

    let seg0_url = format!("http://{addr}/seg-0.m4s");
    let seg1_url = format!("http://{addr}/seg-1.m4s");
    let seg2_url = format!("http://{addr}/seg-2.m4s");
    let track = Representation {
        id: "v0".into(),
        mime: "video/mp4".into(),
        media: vec![seg0_url.clone(), seg1_url.clone(), seg2_url],
        media_ranges: vec![None, None, None],
        media_durations: vec![4.0, 4.0, 4.0],
        ..Default::default()
    };

    // Pre-populate seg-0 and seg-1 with valid checkpoint entries so they are reused.
    let seg0_path = root.join("seg-0000.m4s");
    let seg1_path = root.join("seg-0001.m4s");
    fs::write(&seg0_path, b"seg0-bytes").unwrap();
    fs::write(&seg1_path, b"seg1-bytes!!").unwrap();
    let mut vod = DashCheckpoint::load(&root);
    vod.remember(
        "seg-0000.m4s",
        &dash_file_identity("video", "0", "v0", &seg0_url, None, "video/mp4"),
        10,
    );
    vod.remember(
        "seg-0001.m4s",
        &dash_file_identity("video", "1", "v0", &seg1_url, None, "video/mp4"),
        12,
    );
    vod.save(&root).unwrap();

    let (files, _) = download_dash_primary(
        &track,
        true,
        &root,
        &HashMap::new(),
        "",
        &control,
        &mut vod,
        None,
        3,
        4,
    )
    .unwrap();
    server.join().unwrap();

    assert_eq!(files.len(), 3);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert!(root.join("preview.m3u8").is_file());
    let progress: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(root.join("progress.json")).unwrap()).unwrap();
    assert_eq!(progress["downloaded"].as_u64(), Some(10 + 12 + 5));
    assert_eq!(progress["completed_segments"].as_u64(), Some(3));
    assert_eq!(progress["total_segments"].as_u64(), Some(3));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn dash_vod_downloads_segments_concurrently_and_preserves_exact_order() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    };
    use std::time::{Duration, Instant};

    let root = std::env::temp_dir().join(format!(
        "dash-vod-concurrent-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let gate = Arc::new((Mutex::new(0usize), Condvar::new()));
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let server_gate = Arc::clone(&gate);
    let server_active = Arc::clone(&active);
    let server_max = Arc::clone(&max_active);

    let payloads: HashMap<String, Vec<u8>> = HashMap::from([
        ("/seg-0.m4s".into(), b"SEG-ZERO-0000".to_vec()),
        ("/seg-1.m4s".into(), b"SEG-ONE-11111".to_vec()),
        ("/seg-2.m4s".into(), b"SEG-TWO-22222".to_vec()),
        ("/seg-3.m4s".into(), b"SEG-THREE-333".to_vec()),
    ]);
    let expected_concat: Vec<u8> = [
        b"SEG-ZERO-0000".as_slice(),
        b"SEG-ONE-11111".as_slice(),
        b"SEG-TWO-22222".as_slice(),
        b"SEG-THREE-333".as_slice(),
    ]
    .concat();
    let server_payloads = Arc::new(payloads);

    let server = std::thread::spawn(move || {
        let mut handlers = Vec::new();
        for _ in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            let gate = Arc::clone(&server_gate);
            let active = Arc::clone(&server_active);
            let max_active = Arc::clone(&server_max);
            let payloads = Arc::clone(&server_payloads);
            handlers.push(std::thread::spawn(move || {
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();

                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(current, Ordering::SeqCst);

                // Hold until at least 2 segment requests are simultaneously in flight.
                let (lock, cvar) = &*gate;
                let mut arrived = lock.lock().unwrap();
                *arrived += 1;
                if *arrived >= 2 {
                    cvar.notify_all();
                } else {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while *arrived < 2 {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        let (next, _) = cvar.wait_timeout(arrived, rem).unwrap();
                        arrived = next;
                    }
                }
                drop(arrived);

                let body = payloads.get(&path).expect("known segment path");
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(body).unwrap();
                active.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for handler in handlers {
            handler.join().unwrap();
        }
    });

    let track = Representation {
        id: "v0".into(),
        mime: "video/mp4".into(),
        media: (0..4)
            .map(|i| format!("http://{addr}/seg-{i}.m4s"))
            .collect(),
        media_ranges: vec![None; 4],
        media_durations: vec![4.0; 4],
        ..Default::default()
    };
    let mut vod = DashCheckpoint::load(&root);
    let (files, merged_audio) = download_dash_primary(
        &track,
        true,
        &root,
        &HashMap::new(),
        "",
        &control,
        &mut vod,
        None,
        4,
        4,
    )
    .unwrap();
    server.join().unwrap();

    assert!(merged_audio.is_none());
    assert!(
        max_active.load(Ordering::SeqCst) >= 2,
        "expected >= 2 simultaneous in-flight DASH VOD segments, saw {}",
        max_active.load(Ordering::SeqCst)
    );
    assert_eq!(files.len(), 4);
    let actual_concat: Vec<u8> = files
        .iter()
        .flat_map(|path| fs::read(path).unwrap())
        .collect();
    assert_eq!(actual_concat, expected_concat);
    assert!(root.join("preview.m3u8").is_file());
    let saved = DashCheckpoint::load(&root);
    assert_eq!(saved.records.len(), 4);
    let progress: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(root.join("progress.json")).unwrap()).unwrap();
    assert_eq!(
        progress["downloaded"].as_u64(),
        Some(expected_concat.len() as u64)
    );
    assert_eq!(progress["completed_segments"].as_u64(), Some(4));
    assert_eq!(progress["total_segments"].as_u64(), Some(4));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn parse_mpd_rejects_drm_content_protection_fast_with_clear_chinese_message() {
    let expected = "检测到受 DRM 加密保护的流媒体（Widevine/PlayReady），不支持直接解密下载";
    let cases = [
        r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:cenc="urn:mpeg:cenc:2013" type="static" mediaPresentationDuration="PT10S">
            <Period>
                <AdaptationSet mimeType="video/mp4">
                    <ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc" cenc:default_KID="01234567-89ab-cdef-0123-456789abcdef"/>
                    <SegmentTemplate media="seg-$Number$.m4s" initialization="init.mp4" duration="2"/>
                    <Representation id="v1" bandwidth="1000000" width="1280" height="720"/>
                </AdaptationSet>
            </Period>
        </MPD>"#,
        r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
            <Period>
                <AdaptationSet mimeType="video/mp4">
                    <ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"/>
                    <SegmentTemplate media="seg-$Number$.m4s" initialization="init.mp4" duration="2"/>
                    <Representation id="v1" bandwidth="1000000"/>
                </AdaptationSet>
            </Period>
        </MPD>"#,
        r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
            <Period>
                <AdaptationSet mimeType="video/mp4">
                    <ContentProtection schemeIdUri="urn:uuid:9a04f079-9840-4286-ab92-e65be0885f95"/>
                    <SegmentTemplate media="seg-$Number$.m4s" initialization="init.mp4" duration="2"/>
                    <Representation id="v1" bandwidth="1000000"/>
                </AdaptationSet>
            </Period>
        </MPD>"#,
        r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
            <Period>
                <AdaptationSet mimeType="video/mp4">
                    <ContentProtection schemeIdUri="urn:uuid:94ce86fb-07ff-4f43-adb8-93d2fa968ca2"/>
                    <SegmentTemplate media="seg-$Number$.m4s" initialization="init.mp4" duration="2"/>
                    <Representation id="v1" bandwidth="1000000"/>
                </AdaptationSet>
            </Period>
        </MPD>"#,
    ];
    for (idx, xml) in cases.iter().enumerate() {
        let err = parse_mpd(xml, "https://cdn.example.test/manifest.mpd")
            .expect_err(&format!("case {idx} must fail fast on DRM"));
        assert_eq!(err, expected, "case {idx}");
    }
}

#[test]
fn live_period_begin_tracks_rotated_periods_and_rejects_ambiguous_timelines() {
    let periods = vec![
        DashPeriod {
            id: Some("p2".into()),
            start: Some(20.0),
        },
        DashPeriod {
            id: Some("p3".into()),
            start: Some(40.0),
        },
    ];
    let expired_active = DashPeriod {
        id: Some("p1".into()),
        start: Some(0.0),
    };
    assert_eq!(
        live_period_begin(&periods, Some(&expired_active)).unwrap(),
        0
    );
    let mid_active = DashPeriod {
        id: Some("p1b".into()),
        start: Some(30.0),
    };
    assert_eq!(live_period_begin(&periods, Some(&mid_active)).unwrap(), 1);
    let unanchored = vec![DashPeriod {
        id: Some("p2".into()),
        start: None,
    }];
    assert!(live_period_begin(&unanchored, Some(&expired_active)).is_err());
}

#[test]
fn live_dash_dedups_rotating_signed_urls_across_init_segments_and_subtitles() {
    let files = HashMap::from([
        ("/init.mp4?token=t1".to_string(), b"INIT".to_vec()),
        ("/seg-1.m4s?token=t1".to_string(), b"S1".to_vec()),
        ("/seg-2.m4s?token=t2".to_string(), b"S2".to_vec()),
    ]);
    let (base, server) = serve_dash_files(files, 3);
    let root = std::env::temp_dir().join(format!(
        "dash-rotating-dedup-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();

    let mpd_t1 = r#"<MPD type="dynamic"><Period><Representation id="v" mimeType="video/mp4"><SegmentList duration="2"><Initialization sourceURL="init.mp4?token=t1"/><SegmentURL media="seg-1.m4s?token=t1"/></SegmentList></Representation></Period></MPD>"#;
    let mpd_t2 = r#"<MPD type="dynamic"><Period><Representation id="v" mimeType="video/mp4"><SegmentList duration="2"><Initialization sourceURL="init.mp4?token=t2"/><SegmentURL media="seg-1.m4s?token=t2"/><SegmentURL media="seg-2.m4s?token=t2"/></SegmentList></Representation></Period></MPD>"#;

    let mut live = LiveDashTrack::default();
    let other = LiveDashTrack::default();
    let mut vod = DashCheckpoint::load(&root);
    for xml in [mpd_t1, mpd_t2] {
        let parsed = parse_mpd(xml, &format!("{base}/live.mpd")).unwrap();
        live.append(
            &parsed.representations[0],
            false,
            "video",
            &root,
            &root,
            &HashMap::new(),
            "",
            &control,
            &mut vod,
            None,
            &other,
        )
        .unwrap();
    }
    assert_eq!(server.join().unwrap().len(), 3);
    assert_eq!(live.files.len(), 3);

    let mut subs = Vec::new();
    let sub1 = Representation {
        id: "s".into(),
        mime: "text/vtt".into(),
        lang: "en".into(),
        media: vec!["https://cdn.test/sub-1.vtt?X-Amz-Signature=aaa&X-Amz-Expires=60".into()],
        media_ranges: vec![None],
        media_durations: vec![2.0],
        ..Default::default()
    };
    let sub2 = Representation {
        media: vec![
            "https://cdn.test/sub-1.vtt?X-Amz-Signature=bbb&X-Amz-Expires=60".into(),
            "https://cdn.test/sub-2.vtt?X-Amz-Signature=bbb&X-Amz-Expires=60".into(),
        ],
        media_ranges: vec![None, None],
        media_durations: vec![2.0, 2.0],
        ..sub1.clone()
    };
    assert!(merge_sub_track(&mut subs, &sub1));
    assert!(merge_sub_track(&mut subs, &sub2));
    assert_eq!(subs[0].media.len(), 2);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn live_dash_skips_expired_segments_saves_pause_state_and_drains_independent_audio_period() {
    // An expired live segment is skipped without being marked as downloaded.
    let (bad_url, bad_server) = dash_status_server(vec![404]);
    let root = std::env::temp_dir().join(format!(
        "dash-post-push-audio-period-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let rep = Representation {
        id: "v".into(),
        mime: "video/mp4".into(),
        media: vec![bad_url],
        media_ranges: vec![None],
        media_durations: vec![2.0],
        ..Default::default()
    };
    let mut track = LiveDashTrack::default();
    let mut vod = DashCheckpoint::load(&root);
    track
        .append(
            &rep,
            false,
            "video",
            &root,
            &root,
            &HashMap::new(),
            "",
            &control,
            &mut vod,
            None,
            &LiveDashTrack::default(),
        )
        .unwrap();
    bad_server.join().unwrap();
    assert!(
        track.seen.is_empty(),
        "failed segment push must not poison seen set"
    );
    assert!(track.files.is_empty());
    assert!(track
        .skipped
        .contains(&(live_dash_url_key(&rep.media[0]), None)));

    // 2. Multi-period independent audio_active_period drains Period 0 audio after video advances to Period 1, then pauses cleanly saving state.
    let rec_dir = root.join("multi");
    fs::create_dir_all(&rec_dir).unwrap();
    let rec_control = rec_dir.join("control");
    fs::write(&rec_control, "run").unwrap();
    let pause_control = rec_control.clone();
    let origin = super::super::harness::serve_dynamic(std::sync::Arc::new(move |path, hit| {
        match path {
            "/live.mpd" => {
                if hit == 1 {
                    // Refresh 1: Period p0 has v1+a1; Period p1 already has v2, but p1 audio is not ready yet.
                    Some(
                        br#"<MPD type="dynamic" minimumUpdatePeriod="PT0.4S">
                        <Period id="p0" start="PT0S"><Representation id="v" mimeType="video/mp4"><SegmentList duration="1"><SegmentURL media="v1.m4s"/></SegmentList></Representation><Representation id="a" mimeType="audio/mp4"><SegmentList duration="1"><SegmentURL media="a1.m4s"/></SegmentList></Representation></Period>
                        <Period id="p1" start="PT2S"><Representation id="v" mimeType="video/mp4"><SegmentList duration="1"><SegmentURL media="v2.m4s"/></SegmentList></Representation><Representation id="a" mimeType="audio/mp4"><SegmentList duration="1"/></Representation></Period>
                        </MPD>"#
                            .to_vec(),
                    )
                } else if hit == 2 {
                    let _ = fs::write(&pause_control, "pause");
                    Some(
                        br#"<MPD type="dynamic" minimumUpdatePeriod="PT0.4S">
                        <Period id="p0" start="PT0S"><Representation id="v" mimeType="video/mp4"><SegmentList duration="1"><SegmentURL media="v1.m4s"/></SegmentList></Representation><Representation id="a" mimeType="audio/mp4"><SegmentList duration="1"><SegmentURL media="a1.m4s"/></SegmentList></Representation></Period>
                        <Period id="p1" start="PT2S"><Representation id="v" mimeType="video/mp4"><SegmentList duration="1"><SegmentURL media="v2.m4s"/></SegmentList></Representation><Representation id="a" mimeType="audio/mp4"><SegmentList duration="1"/></Representation></Period>
                        </MPD>"#
                            .to_vec(),
                    )
                } else if hit == 3 {
                    // Resume: p0 publishes final a2, p1 publishes a3 while still dynamic.
                    Some(
                        br#"<MPD type="dynamic" minimumUpdatePeriod="PT0.4S">
                        <Period id="p0" start="PT0S"><Representation id="v" mimeType="video/mp4"><SegmentList duration="1"><SegmentURL media="v1.m4s"/></SegmentList></Representation><Representation id="a" mimeType="audio/mp4"><SegmentList duration="1"><SegmentURL media="a1.m4s"/><SegmentURL media="a2.m4s"/></SegmentList></Representation></Period>
                        <Period id="p1" start="PT2S"><Representation id="v" mimeType="video/mp4"><SegmentList duration="1"><SegmentURL media="v2.m4s"/></SegmentList></Representation><Representation id="a" mimeType="audio/mp4"><SegmentList duration="1"><SegmentURL media="a3.m4s"/></SegmentList></Representation></Period>
                        </MPD>"#
                            .to_vec(),
                    )
                } else {
                    // Refresh 4 transitions to static while pause arrives -> must NOT publish partial output!
                    let _ = fs::write(&pause_control, "pause");
                    Some(
                        br#"<MPD type="static">
                        <Period id="p0" start="PT0S"><Representation id="v" mimeType="video/mp4"><SegmentList duration="1"><SegmentURL media="v1.m4s"/></SegmentList></Representation><Representation id="a" mimeType="audio/mp4"><SegmentList duration="1"><SegmentURL media="a1.m4s"/><SegmentURL media="a2.m4s"/></SegmentList></Representation></Period>
                        <Period id="p1" start="PT2S"><Representation id="v" mimeType="video/mp4"><SegmentList duration="1"><SegmentURL media="v2.m4s"/></SegmentList></Representation><Representation id="a" mimeType="audio/mp4"><SegmentList duration="1"><SegmentURL media="a3.m4s"/></SegmentList></Representation></Period>
                        </MPD>"#
                            .to_vec(),
                    )
                }
            }
            "/v1.m4s" => Some(b"V1".to_vec()),
            "/v2.m4s" => Some(b"V2".to_vec()),
            "/a1.m4s" => Some(b"A1".to_vec()),
            "/a2.m4s" => Some(b"A2".to_vec()),
            "/a3.m4s" => Some(b"A3".to_vec()),
            _ => None,
        }
    }));
    let mpd_url = format!("{}/live.mpd", origin.base);
    let err = download_dash_selected(
        &mpd_url,
        &HashMap::new(),
        "",
        &rec_dir,
        &rec_control,
        0,
        0,
        "",
        false,
        "",
        2,
        0,
    )
    .unwrap_err();
    assert_eq!(err, "paused");
    assert!(!rec_dir.join("muxed.mp4").exists());
    let (p_act, a_act, _, _, _, loaded_v, loaded_a, _) =
        load_live_dash_state(&rec_dir, &rec_dir.join("audio"))
            .expect("paused live DASH must persist state");
    assert_eq!(p_act.and_then(|p| p.id), Some("p1".into()));
    assert_eq!(a_act.and_then(|p| p.id), Some("p0".into()));
    assert_eq!(loaded_v.files.len(), 2);
    assert_eq!(loaded_a.files.len(), 1);

    // Resume on Refresh 2: audio must drain a2 from p0 AND advance to a3 in p1; pause before static publish must still return paused!
    fs::write(&rec_control, "run").unwrap();
    let err2 = download_dash_selected(
        &mpd_url,
        &HashMap::new(),
        "",
        &rec_dir,
        &rec_control,
        0,
        0,
        "",
        false,
        "",
        2,
        0,
    )
    .unwrap_err();
    assert_eq!(err2, "paused");
    let (_, a_act2, _, _, _, _, loaded_a2, _) =
        load_live_dash_state(&rec_dir, &rec_dir.join("audio")).unwrap();
    assert_eq!(a_act2.and_then(|p| p.id), Some("p1".into()));
    assert_eq!(
        loaded_a2.files.len(),
        3,
        "audio must drain a2 in p0 and append a3 in p1"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn dynamic_segment_timeline_clips_future_segments_with_ast_and_expires_old_periods() {
    let xml = r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" timeShiftBufferDepth="PT3S">
        <Period id="p0" start="PT0S" duration="PT4S">
            <Representation id="v" mimeType="video/mp4">
                <SegmentTemplate timescale="1" media="p0-$Number$.m4s">
                    <SegmentTimeline><S t="0" d="2" r="1"/></SegmentTimeline>
                </SegmentTemplate>
            </Representation>
        </Period>
        <Period id="p1" start="PT4S">
            <Representation id="v" mimeType="video/mp4">
                <SegmentTemplate timescale="1" media="p1-$Number$.m4s">
                    <SegmentTimeline><S t="0" d="2" r="3"/></SegmentTimeline>
                </SegmentTemplate>
            </Representation>
        </Period>
    </MPD>"#;
    // At now = 7.5s: cutoff = 4.5s -> p0 (0..4s) is expired!
    // In p1 (start=4s): live_end = 7.5 - 4.0 = 3.5s -> only segment 1 (0..2s) is ready; segments 2..4 (end 4,6,8s) are clipped!
    let parsed = parse_mpd_at(xml, "https://cdn.test/live.mpd", 7.5).unwrap();
    assert!(parsed.expired_periods.contains(&0));
    assert!(parsed.representations[0].media.is_empty());
    assert_eq!(
        parsed.representations[1].media,
        ["https://cdn.test/p1-1.m4s"]
    );
    assert_eq!(parsed.representations[1].live_end, Some(6.0));

    // Also verify download_live_dash skips an empty early Period when primary_active.is_none() and a later non-expired Period already has segments.
    let (seg_url, seg_server) = dash_status_server(vec![200, 403]);
    let multi_empty_first = format!(
        r#"<MPD type="dynamic" minimumUpdatePeriod="PT0.4S">
            <Period id="early" start="PT0S"><Representation id="v" mimeType="video/mp4"><SegmentList duration="1"/></Representation></Period>
            <Period id="active" start="PT2S"><Representation id="v" mimeType="video/mp4"><SegmentList duration="1"><SegmentURL media="{seg_url}"/></SegmentList></Representation></Period>
        </MPD>"#
    );
    let root = std::env::temp_dir().join(format!(
        "dash-skip-empty-first-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let manifest = parse_mpd(&multi_empty_first, &seg_url).unwrap();
    let res = download_live_dash(
        manifest,
        multi_empty_first,
        &seg_url,
        &HashMap::new(),
        "",
        &root,
        &control,
        0,
        0,
        "",
        false,
        "",
        0,
        &mut DashCheckpoint::load(&root),
    );
    assert!(res.unwrap_err().contains("HTTP 403"));
    assert_eq!(fs::read(root.join("seg-0000.m4s")).unwrap(), b"ok");
    seg_server.join().unwrap();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn dash_vod_reports_pause_then_cancel_and_download_one_retries_atomically_without_sidecars() {
    // 1. download_one retries transient 503 and leaves no .progress.json / .response.json sidecars.
    let root = std::env::temp_dir().join(format!(
        "dash-m4-4-5-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();

    let (init_url, init_server) = dash_status_server(vec![503, 200]);
    let init_dest = root.join("init.mp4");
    download_one(
        &init_url,
        None,
        &HashMap::new(),
        "",
        &init_dest,
        &control,
        RetryPolicy::vod(),
    )
    .unwrap();
    init_server.join().unwrap();
    assert_eq!(fs::read(&init_dest).unwrap(), b"ok");
    assert!(!init_dest.with_extension("progress.json").exists());
    assert!(!init_dest.with_extension("response.json").exists());
    assert!(!root.join(".init.mp4.part").exists());

    // 2. A paused DASH primary download reports cancellation after the control changes to cancel.
    let pause_control = control.clone();
    let origin = super::super::harness::serve_dynamic(std::sync::Arc::new(move |path, _| {
        if path == "/s0.m4s" {
            fs::write(&pause_control, "pause").unwrap();
        }
        Some(b"SEG".to_vec())
    }));
    let track = Representation {
        id: "v".into(),
        mime: "video/mp4".into(),
        media: vec![
            format!("{}/s0.m4s", origin.base),
            format!("{}/s1.m4s", origin.base),
        ],
        media_ranges: vec![None, None],
        media_durations: vec![2.0, 2.0],
        ..Default::default()
    };
    let mut vod = DashCheckpoint::load(&root);
    let mut download = || {
        download_dash_primary(
            &track,
            true,
            &root,
            &HashMap::new(),
            "",
            &control,
            &mut vod,
            None,
            2,
            2,
        )
        .unwrap_err()
    };
    assert_eq!(download(), "paused");
    fs::write(&control, "cancel").unwrap();
    assert_eq!(download(), "canceled");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn live_dash_period_transition_pause_preserves_seen_and_retry_honors_finish() {
    let root = std::env::temp_dir().join(format!(
        "dash-t3-live-fixes-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();

    let p0_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let p0_hits_srv = std::sync::Arc::clone(&p0_hits);
    let pause_control = control.clone();
    let pause_on_p1 = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let pause_on_p1_srv = std::sync::Arc::clone(&pause_on_p1);
    let origin = super::super::harness::serve_dynamic(std::sync::Arc::new(move |path, _| {
        if path == "/p0-seg0.m4s" {
            p0_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        if path == "/p1-seg0.m4s"
            && pause_on_p1_srv.swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            let _ = fs::write(&pause_control, "pause");
        }
        Some(b"MOOFMDAT".to_vec())
    }));

    let mut vod = DashCheckpoint::load(&root);
    let other = LiveDashTrack::default();
    let mut live_track = LiveDashTrack::default();
    let rep_p0 = Representation {
        id: "v".into(),
        period: 0,
        mime: "video/mp4".into(),
        init: Some(format!("{}/init.mp4", origin.base)),
        media: vec![format!("{}/p0-seg0.m4s", origin.base)],
        media_ranges: vec![None],
        media_durations: vec![2.0],
        ..Default::default()
    };
    live_track
        .append(
            &rep_p0,
            false,
            "video",
            &root,
            &root,
            &HashMap::new(),
            "",
            &control,
            &mut vod,
            None,
            &other,
        )
        .unwrap();
    assert_eq!(live_track.durations.len(), 1);
    assert_eq!(live_track.seen.len(), 1);
    assert_eq!(p0_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Next period with same init: pause right before/during first segment of Period 1 -> must NOT wipe Period 0 `seen`!
    fs::write(&control, "pause").unwrap();
    let rep_p1 = Representation {
        id: "v".into(),
        period: 1,
        mime: "video/mp4".into(),
        init: Some(format!("{}/init.mp4", origin.base)),
        media: vec![format!("{}/p1-seg0.m4s", origin.base)],
        media_ranges: vec![None],
        media_durations: vec![2.0],
        ..Default::default()
    };
    let paused_err = live_track
        .append(
            &rep_p1,
            true,
            "video",
            &root,
            &root,
            &HashMap::new(),
            "",
            &control,
            &mut vod,
            None,
            &other,
        )
        .unwrap_err();
    assert_eq!(paused_err, "paused");
    assert_eq!(
        live_track.seen.len(),
        1,
        "Period 0 seen set must survive uncommitted next_period pause"
    );

    // Resuming on Period 0 must skip already-seen p0-seg0.m4s without re-downloading or duplicating!
    fs::write(&control, "run").unwrap();
    assert!(!live_track.has_new_media(&rep_p0, false));
    live_track
        .append(
            &rep_p0,
            false,
            "video",
            &root,
            &root,
            &HashMap::new(),
            "",
            &control,
            &mut vod,
            None,
            &other,
        )
        .unwrap();
    assert_eq!(live_track.durations.len(), 1);
    assert_eq!(p0_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    // BUG-T3-3: `finish` during retry backoff returns `"finish"` (not `"canceled"`), and `append` keeps existing segments cleanly!
    let finish_control = control.clone();
    let retry_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let retry_addr = retry_listener.local_addr().unwrap();
    let retry_srv = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = retry_listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            let _ = std::io::Write::write_all(
                &mut stream,
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            let _ = fs::write(&finish_control, "finish");
        }
    });
    let finish_err = save_dash_segment_with_retry(
        &format!("http://127.0.0.1:{}/live-tail.m4s", retry_addr.port()),
        &HashMap::new(),
        "",
        &root.join("tail.m4s"),
        &control,
        None,
        true,
        RetryPolicy::vod(),
    )
    .map_err(String::from)
    .unwrap_err();
    retry_srv.join().unwrap();
    assert_eq!(finish_err, "finish");

    // `append` receiving `"finish"` returns Ok(()) preserving recorded `durations`.
    live_track
        .append(
            &rep_p1,
            true,
            "video",
            &root,
            &root,
            &HashMap::new(),
            "",
            &control,
            &mut vod,
            None,
            &other,
        )
        .unwrap();
    assert_eq!(live_track.durations.len(), 1);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn live_dash_url_key_preserves_time_query_segments_while_stripping_signatures() {
    for param in ["t", "ts", "timestamp", "e"] {
        let s1 = live_dash_url_key(&format!(
            "https://cdn.example.test/live/chunk.m4s?{param}=1000&token=rot1"
        ));
        let s2 = live_dash_url_key(&format!(
            "https://cdn.example.test/live/chunk.m4s?{param}=2000&token=rot2"
        ));
        let s1_rotated = live_dash_url_key(&format!(
            "https://cdn.example.test/live/chunk.m4s?{param}=1000&token=rot9"
        ));
        assert_ne!(s1, s2, "segment query ?{param}= must not collide");
        assert_eq!(s1, s1_rotated, "rotating token must still deduplicate");
    }
}

#[test]
fn parse_mpd_for_recording_scopes_period_cursors_per_track_kind() {
    let xml = r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z">
        <Period id="p0" start="PT0S" duration="PT200S">
            <AdaptationSet contentType="video" mimeType="video/mp4">
                <SegmentTemplate duration="10" media="p0/v-$Number$.m4s"/>
                <Representation id="v" bandwidth="1000000"/>
            </AdaptationSet>
            <AdaptationSet contentType="audio" mimeType="audio/mp4">
                <SegmentTemplate duration="10" media="p0/a-$Number$.m4s"/>
                <Representation id="a" bandwidth="128000"/>
            </AdaptationSet>
        </Period>
        <Period id="p1" start="PT200S">
            <AdaptationSet contentType="video" mimeType="video/mp4">
                <SegmentTemplate duration="10" media="p1/v-$Number$.m4s"/>
                <Representation id="v" bandwidth="1000000"/>
            </AdaptationSet>
            <AdaptationSet contentType="audio" mimeType="audio/mp4">
                <SegmentTemplate duration="10" media="p1/a-$Number$.m4s"/>
                <Representation id="a" bandwidth="128000"/>
            </AdaptationSet>
        </Period>
    </MPD>"#;
    // Video already advanced to p1 (end=210s), while audio is still at the end of p0 (end=200s).
    // At now=280s without timeShiftBufferDepth, default lookback is 220..280s, so audio in p1
    // MUST still anchor at p1 start (200s -> p1/a-1.m4s, p1/a-2.m4s, ...), NOT skip 200..220s!
    let cursors = vec![
        LiveTrackCursor {
            period: DashPeriod {
                id: Some("p1".into()),
                start: Some(200.0),
            },
            id: "v".into(),
            mime: "video/mp4".into(),
            end: Some(210.0),
            kind: Some(0),
        },
        LiveTrackCursor {
            period: DashPeriod {
                id: Some("p0".into()),
                start: Some(0.0),
            },
            id: "a".into(),
            mime: "audio/mp4".into(),
            end: Some(200.0),
            kind: Some(1),
        },
    ];
    let parsed = parse_mpd_for_recording(
        xml,
        "https://cdn.test/live.mpd",
        280.0,
        32 * 1024 * 1024,
        &cursors,
    )
    .unwrap();
    let p1_video = parsed
        .representations
        .iter()
        .find(|r| r.period == 1 && r.id == "v")
        .unwrap();
    let p1_audio = parsed
        .representations
        .iter()
        .find(|r| r.period == 1 && r.id == "a")
        .unwrap();
    assert_eq!(p1_video.media[0], "https://cdn.test/p1/v-2.m4s");
    assert_eq!(
        p1_audio.media[0], "https://cdn.test/p1/a-1.m4s",
        "audio advancing from p0 into p1 must retain initial p1 segments"
    );
    assert_eq!(p1_audio.media.len(), 8);
}

#[test]
fn live_dash_init_only_pause_resumes_cleanly_across_period_init_rollover() {
    let root = std::env::temp_dir().join(format!(
        "dash-g4-3-init-rollover-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let pause_ctrl = control.clone();
    let pause_after_init = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let server_flag = std::sync::Arc::clone(&pause_after_init);
    let origin =
        super::super::harness::serve_dynamic(std::sync::Arc::new(move |path, _| match path {
            "/p0-init.mp4" => Some(b"INIT-P0".to_vec()),
            "/p0-s1.m4s" => {
                if server_flag.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    let _ = fs::write(&pause_ctrl, "pause");
                }
                Some(b"MEDIA-P0-S1".to_vec())
            }
            "/p1-init.mp4" => Some(b"INIT-P1".to_vec()),
            "/p1-s1.m4s" => Some(b"MEDIA-P1-S1".to_vec()),
            _ => None,
        }));

    let mut vod = DashCheckpoint::load(&root);
    let other = LiveDashTrack::default();
    let mut track = LiveDashTrack::default();
    let rep_p0 = Representation {
        id: "v".into(),
        mime: "video/mp4".into(),
        init: Some(format!("{}/p0-init.mp4", origin.base)),
        media: vec![format!("{}/p0-s1.m4s", origin.base)],
        media_ranges: vec![None],
        media_durations: vec![2.0],
        ..Default::default()
    };
    let err = track
        .append(
            &rep_p0,
            false,
            "video",
            &root,
            &root,
            &HashMap::new(),
            "",
            &control,
            &mut vod,
            None,
            &other,
        )
        .unwrap_err();
    assert_eq!(err, "paused");
    assert_eq!(track.files.len(), 1);
    assert!(track.durations.is_empty());

    // Persist and reload state (`active = None`, `files = ["init.mp4"]`, `durations = []`).
    save_live_dash_state(
        &root,
        &None,
        &None,
        &None,
        &[],
        &Some((strip_representation_media(&rep_p0), None)),
        (&track, &other),
        &[],
    )
    .unwrap();
    let (active, _, _, _, _, mut resumed, _, _) =
        load_live_dash_state(&root, &root.join("audio")).unwrap();
    assert!(active.is_none());
    assert!(!resumed.resumed_gap);

    // Stream rolled to Period 1 with a brand new initialization URL while paused.
    fs::write(&control, "run").unwrap();
    let rep_p1 = Representation {
        id: "v".into(),
        mime: "video/mp4".into(),
        init: Some(format!("{}/p1-init.mp4", origin.base)),
        media: vec![format!("{}/p1-s1.m4s", origin.base)],
        media_ranges: vec![None],
        media_durations: vec![2.0],
        ..Default::default()
    };
    resumed
        .append(
            &rep_p1,
            false,
            "video",
            &root,
            &root,
            &HashMap::new(),
            "",
            &control,
            &mut vod,
            None,
            &other,
        )
        .unwrap();
    assert_eq!(resumed.files.len(), 2);
    assert_eq!(resumed.durations, vec![2.0]);
    assert_eq!(fs::read(root.join("init.mp4")).unwrap(), b"INIT-P1");
    assert_eq!(fs::read(root.join("seg-0001.m4s")).unwrap(), b"MEDIA-P1-S1");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn live_dash_mid_batch_pause_and_missing_segment_persist_exact_cursor() {
    let root = std::env::temp_dir().join(format!(
        "dash-g4-4-mid-batch-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let ctrl = control.clone();
    let phase = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let srv_phase = std::sync::Arc::clone(&phase);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        while let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 2048];
            let count = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..count]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            let current_phase = srv_phase.load(std::sync::atomic::Ordering::SeqCst);
            if path == "/6.m4s" && current_phase == 0 {
                let _ = fs::write(&ctrl, "pause");
            }
            if path == "/7.m4s" && current_phase == 1 {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 4\r\nConnection: close\r\n\r\ngone",
                );
                continue;
            }
            if path == "/9.m4s" && current_phase == 1 {
                let _ = fs::write(&ctrl, "pause");
            }
            if path == "/live.mpd" && current_phase == 2 {
                let _ = fs::write(&ctrl, "pause");
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                break;
            }
            let byte = path
                .trim_start_matches('/')
                .strip_suffix(".m4s")
                .and_then(|n| n.parse::<u8>().ok())
                .unwrap_or(0);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(&[byte]);
        }
    });

    let make_xml = |elapsed_secs: i64| {
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let ts = now_secs - elapsed_secs;
        let days = ts.div_euclid(86_400);
        let rem = ts.rem_euclid(86_400);
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let mut y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        if m <= 2 {
            y += 1;
        }
        let ast = format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
            rem / 3600,
            (rem % 3600) / 60,
            rem % 60
        );
        format!(
            r#"<MPD type="dynamic" minimumUpdatePeriod="PT0.4S" availabilityStartTime="{ast}"><Period id="p0" start="PT0S"><SegmentTemplate duration="10" media="{base_url}/$Number$.m4s"/><Representation id="v" mimeType="video/mp4"/></Period></MPD>"#,
        )
    };
    let mpd_url = format!("{base_url}/live.mpd");
    let mut vod = DashCheckpoint::load(&root);

    // Run 1 at elapsed=~105s (batch 5..=10): pauses after #5 (end=50s).
    let xml1 = make_xml(105);
    let err1 = download_live_dash(
        parse_mpd(&xml1, &mpd_url).unwrap(),
        xml1,
        &mpd_url,
        &HashMap::new(),
        "",
        &root,
        &control,
        0,
        0,
        "",
        false,
        "",
        0,
        &mut vod,
    )
    .unwrap_err();
    assert_eq!(err1, "paused");
    let (_, _, _, cursors1, _, loaded1, _, _) =
        load_live_dash_state(&root, &root.join("audio")).unwrap();
    assert_eq!(loaded1.files.len(), 1);
    assert_eq!(cursors1[0].end, Some(50.0));

    // Run 2 at elapsed=~155s (no timeShiftBufferDepth): must NOT skip #6..#10 except the
    // missing one. Downloads #6 (end=60s), leaves a gap for the 404 on #7, downloads #8
    // (end=80s) and pauses at #9 -> must persist #6 and #8.
    phase.store(1, std::sync::atomic::Ordering::SeqCst);
    fs::write(&control, "run").unwrap();
    let xml2 = make_xml(155);
    let err2 = download_live_dash(
        parse_mpd(&xml2, &mpd_url).unwrap(),
        xml2,
        &mpd_url,
        &HashMap::new(),
        "",
        &root,
        &control,
        0,
        0,
        "",
        false,
        "",
        0,
        &mut vod,
    )
    .unwrap_err();
    assert_eq!(err2, "paused");
    let (_, _, _, cursors2, _, loaded2, _, _) =
        load_live_dash_state(&root, &root.join("audio")).unwrap();
    assert_eq!(
        loaded2.files.len(),
        3,
        "segments #6 and #8 around the missing #7 must be persisted"
    );
    assert!(
        loaded2.files[2].to_string_lossy().ends_with("-period.m4s"),
        "the segment after a gap starts a discontinuity"
    );
    assert_eq!(cursors2[0].end, Some(80.0));

    // Run 3 at elapsed=~155s: resumes cleanly at #9 and downloads #9..=#15.
    phase.store(2, std::sync::atomic::Ordering::SeqCst);
    fs::write(&control, "run").unwrap();
    let xml3 = make_xml(155);
    let err3 = download_live_dash(
        parse_mpd(&xml3, &mpd_url).unwrap(),
        xml3,
        &mpd_url,
        &HashMap::new(),
        "",
        &root,
        &control,
        0,
        0,
        "",
        false,
        "",
        0,
        &mut vod,
    )
    .unwrap_err();
    assert_eq!(err3, "paused");
    let (_, _, _, _, _, loaded3, _, _) = load_live_dash_state(&root, &root.join("audio")).unwrap();
    let recorded_nums: Vec<u8> = loaded3
        .files
        .iter()
        .map(|p| fs::read(p).unwrap()[0])
        .collect();
    let mut expected: Vec<u8> = vec![5, 6];
    expected.extend(8..=15);
    assert_eq!(recorded_nums, expected);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn expand_timeline_guards_u64_max_underflow_and_tracks_clipped_live_presentation_starts() {
    // 1. G4-5: r="-1" with live_clip and t + d > u64::MAX or saturating to u64::MAX never panics/underflows.
    let near_max = u64::MAX - 5;
    let overflow_xml = format!(
        r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z">
            <Period start="PT0S">
                <Representation id="v" mimeType="video/mp4">
                    <SegmentTemplate timescale="1" presentationTimeOffset="{near_max}" media="s-$Number$.m4s">
                        <SegmentTimeline><S t="{near_max}" d="10" r="-1"/></SegmentTimeline>
                    </SegmentTemplate>
                </Representation>
            </Period>
        </MPD>"#
    );
    assert!(parse_mpd_at(&overflow_xml, "https://cdn.test/live.mpd", 100.0).is_err());

    let safe_max = u64::MAX - 25;
    let valid_near_max_xml = format!(
        r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z">
            <Period start="PT0S">
                <Representation id="v" mimeType="video/mp4">
                    <SegmentTemplate timescale="1" presentationTimeOffset="{safe_max}" media="s-$Number$.m4s">
                        <SegmentTimeline><S t="{safe_max}" d="10" r="-1"/></SegmentTimeline>
                    </SegmentTemplate>
                </Representation>
            </Period>
        </MPD>"#
    );
    let parsed_near = parse_mpd_at(&valid_near_max_xml, "https://cdn.test/live.mpd", 15.0).unwrap();
    assert_eq!(parsed_near.representations[0].media.len(), 1);

    // 2. G4-6: Clipped period_duration + timeline gap records exact clipped duration and explicit first_presentation_start.
    let gapped_xml = r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z">
        <Period id="p0" start="PT10S" duration="PT15S">
            <Representation id="v" mimeType="video/mp4">
                <SegmentTemplate timescale="1" media="v-$Time$.m4s">
                    <SegmentTimeline>
                        <S t="2" d="4"/>
                        <S t="12" d="4"/>
                    </SegmentTimeline>
                </SegmentTemplate>
            </Representation>
        </Period>
    </MPD>"#;
    let parsed_gap = parse_mpd_at(gapped_xml, "https://cdn.test/live.mpd", 30.0).unwrap();
    let rep = &parsed_gap.representations[0];
    // Segment 1: 2..6s (dur 4.0, abs start 12.0); Segment 2: 12..16s clipped to 15s (dur 3.0, abs start 22.0, end 25.0).
    assert_eq!(rep.media_durations, vec![4.0, 3.0]);
    assert_eq!(rep.media_presentation_starts, vec![12.0, 22.0]);
    assert_eq!(rep.live_end, Some(25.0));

    let files = HashMap::from([
        ("/v-2.m4s".to_string(), b"S1".to_vec()),
        ("/v-12.m4s".to_string(), b"S2".to_vec()),
    ]);
    let (base, server) = serve_dash_files(files, 2);
    let root = std::env::temp_dir().join(format!(
        "dash-g4-6-starts-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();
    let mut live_rep = rep.clone();
    for url in &mut live_rep.media {
        *url = url.replace("https://cdn.test", &base);
    }
    let mut live_track = LiveDashTrack::default();
    live_track
        .append(
            &live_rep,
            false,
            "video",
            &root,
            &root,
            &HashMap::new(),
            "",
            &control,
            &mut DashCheckpoint::load(&root),
            None,
            &LiveDashTrack::default(),
        )
        .unwrap();
    server.join().unwrap();
    assert_eq!(
        live_track.first_presentation_start,
        Some(12.0),
        "must record explicit first segment start (12.0), not live_end - sum(durations) (18.0)"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn finish_dash_preserves_multi_period_temp_files_for_worker_publish_and_drm_catches_all_schemes() {
    // 1. G4-8: ClearKey, DASH-IF ClearKey, WisePlay, ChinaDRM, and bare mp4protection (except value="none").
    for scheme in [
        r#"schemeIdUri="urn:uuid:e2719d58-a985-b3c9-781a-b030af78d30e""#,
        r#"schemeIdUri="urn:uuid:1077efec-c0b2-4d02-ace3-3c1e52e2fb4b""#,
        r#"schemeIdUri="urn:uuid:94ce86fb-07ff-4f43-adb8-93d2fa968ca2""#,
        r#"schemeIdUri="urn:uuid:3d5e6d35-9b9a-41e8-b843-dd3c6e72c42c""#,
        r#"schemeIdUri="urn:uuid:79f0049a-4098-8642-ab92-e65be0885f95""#,
        r#"schemeIdUri="urn:mpeg:dash:mp4protection:2011""#,
    ] {
        let xml = format!(
            r#"<MPD type="static" mediaPresentationDuration="PT4S"><Period><AdaptationSet mimeType="video/mp4"><ContentProtection {scheme}/><SegmentTemplate media="s$Number$.m4s" duration="2"/><Representation id="v" bandwidth="500000"/></AdaptationSet></Period></MPD>"#
        );
        assert!(
            parse_mpd(&xml, "https://cdn.test/m.mpd").is_err(),
            "must reject DRM scheme: {scheme}"
        );
    }
    let clear_xml = r#"<MPD type="static" mediaPresentationDuration="PT4S"><Period><AdaptationSet mimeType="video/mp4"><ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="none"/><SegmentTemplate media="s$Number$.m4s" duration="2"/><Representation id="v" bandwidth="500000"/></AdaptationSet></Period></MPD>"#;
    assert!(
        parse_mpd(clear_xml, "https://cdn.test/m.mpd").is_ok(),
        "explicit value=\"none\" on mp4protection must remain downloadable"
    );

    // 2. G4-7: finish_dash must NOT delete seg-*-init.mp4 / seg-*-period.m4s before complete_payload.
    let ffmpeg = crate::media::merge::locate_ffmpeg().expect("configure HLS_FFMPEG");
    let root = std::env::temp_dir().join(format!(
        "dash-g4-7-preserve-temp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(root.join("audio")).unwrap();
    let seg = root.join("seg-0001-period.m4s");
    let built = Command::new(&ffmpeg)
        .args([
            "-y",
            "-nostdin",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=64x48:d=0.3:r=10",
            "-c:v",
            "mpeg4",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
            "-f",
            "mp4",
        ])
        .arg(&seg)
        .status()
        .is_ok_and(|s| s.success());
    assert!(built, "ffmpeg must build fragmented mp4 fixture");
    if built {
        let p1_init = root.join("seg-0000-init.mp4");
        let a1_period = root.join("audio/seg-0001-period.m4s");
        fs::copy(&seg, &p1_init).unwrap();
        fs::copy(&seg, &a1_period).unwrap();
        fs::write(
            root.join("local.m3u8"),
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"seg-0000-init.mp4\"\n#EXTINF:0.300,\nseg-0001-period.m4s\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let control = root.join("control");
        fs::write(&control, "run").unwrap();
        let mut vod = DashCheckpoint::load(&root);
        let out = finish_dash(
            &root,
            false,
            None,
            Vec::new(),
            &HashMap::new(),
            "",
            &control,
            &mut vod,
        )
        .unwrap();
        assert!(out.is_file());
        assert!(
            p1_init.is_file() && seg.is_file() && a1_period.is_file(),
            "finish_dash must preserve multi-period temp files until complete_payload succeeds"
        );
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn dash_live_refresh_retries_transient_connection_resets_and_aborts_on_policy_or_control() {
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let root = std::env::temp_dir().join(format!(
        "dash-refresh-reset-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let control = root.join("control");
    fs::write(&control, "run").unwrap();

    // 1. Two transient connection resets recover on retry #2 (250ms + 500ms).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let srv_hits = Arc::clone(&hits);
    let server = std::thread::spawn(move || {
        for idx in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            srv_hits.fetch_add(1, Ordering::SeqCst);
            if idx < 2 {
                drop(stream);
            } else {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\n<MPD/>\n",
                    )
                    .unwrap();
            }
        }
    });
    let started = Instant::now();
    let url = format!("http://{addr}/live.mpd");
    let refreshed = refresh_live_manifest(
        &url,
        &HashMap::new(),
        "",
        &control,
        RetryPolicy::exponential(std::time::Duration::from_millis(250), 3),
    )
    .unwrap();
    server.join().unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    assert_eq!(refreshed, Some((b"<MPD/>\n".to_vec(), url)));
    assert!(
        started.elapsed() >= Duration::from_millis(650),
        "expected ~750ms backoff across 2 retries, got {:?}",
        started.elapsed()
    );

    // 2. Three consecutive resets exhaust the 2 bounded retries and return error.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let fail_hits = Arc::new(AtomicUsize::new(0));
    let srv_hits = Arc::clone(&fail_hits);
    let server = std::thread::spawn(move || {
        for _ in 0..3 {
            let (stream, _) = listener.accept().unwrap();
            srv_hits.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    let err = refresh_live_manifest(
        &format!("http://{addr}/live.mpd"),
        &HashMap::new(),
        "",
        &control,
        RetryPolicy::exponential(std::time::Duration::from_millis(250), 2),
    )
    .unwrap_err();
    server.join().unwrap();
    assert_eq!(fail_hits.load(Ordering::SeqCst), 3);
    assert!(!err.is_empty());

    // 3. Fatal policy error (e.g. invalid manual proxy) aborts immediately without retry sleep.
    let abort_policy = RetryPolicy::exponential(Duration::from_secs(5), 1);
    let abort_deadline = Duration::from_secs(2);
    let t_policy = Instant::now();
    let policy_err = refresh_live_manifest(
        "http://127.0.0.1:1/live.mpd",
        &HashMap::new(),
        crate::net_policy::INVALID_MANUAL_PROXY,
        &control,
        abort_policy,
    )
    .unwrap_err();
    assert!(policy_err.contains("代理"), "{policy_err}");
    assert!(t_policy.elapsed() < abort_deadline);

    // 4. Control word ("finish") aborts retry sleep immediately and returns Ok(None).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let wake_ctrl = control.clone();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 512];
        let _ = std::io::Read::read(&mut stream, &mut buf);
        stream
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
        drop(stream);
        std::thread::sleep(Duration::from_millis(40));
        fs::write(&wake_ctrl, "finish").unwrap();
    });
    let t_wake = Instant::now();
    let finished = refresh_live_manifest(
        &format!("http://{addr}/live.mpd"),
        &HashMap::new(),
        "",
        &control,
        abort_policy,
    )
    .unwrap();
    let elapsed = t_wake.elapsed();
    server.join().unwrap();
    assert_eq!(finished, None);
    assert!(elapsed < abort_deadline, "finish took {elapsed:?}");

    // 5. Cloud CDN signed DASH segment identities match across token refresh while keeping ?t=/?seq= distinct.
    let oss_seg_1 = dash_file_identity(
        "video",
        "0",
        "v0",
        "https://bucket.oss-cn-beijing.aliyuncs.com/dash/seg-1.m4s?t=1000&OSSAccessKeyId=A1&Expires=100&Signature=S1",
        None,
        "video/mp4",
    );
    let oss_seg_1_rot = dash_file_identity(
        "video",
        "0",
        "v0",
        "https://bucket.oss-cn-beijing.aliyuncs.com/dash/seg-1.m4s?t=1000&x-oss-credential=C2&x-oss-date=20261126T000000Z&x-oss-expires=900&x-oss-signature=S2",
        None,
        "video/mp4",
    );
    let oss_seg_2 = dash_file_identity(
        "video",
        "0",
        "v0",
        "https://bucket.oss-cn-beijing.aliyuncs.com/dash/seg-1.m4s?t=2000&x-oss-credential=C2&x-oss-date=20261126T000000Z&x-oss-expires=900&x-oss-signature=S2",
        None,
        "video/mp4",
    );
    assert_eq!(oss_seg_1, oss_seg_1_rot);
    assert_ne!(oss_seg_1, oss_seg_2);

    // 6. W3-A3: HTTP 503 on attempts 0..=2 followed by a transport reset on final `attempt == 3`
    // returns the real transport error immediately without extra backoff sleep or generic message.
    fs::write(&control, "run").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mixed_hits = Arc::new(AtomicUsize::new(0));
    let srv_hits = Arc::clone(&mixed_hits);
    let server = std::thread::spawn(move || {
        for idx in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            srv_hits.fetch_add(1, Ordering::SeqCst);
            if idx < 3 {
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            } else {
                drop(stream);
            }
        }
    });
    let mixed_err = refresh_live_manifest(
        &format!("http://{addr}/live.mpd"),
        &HashMap::new(),
        "",
        &control,
        RetryPolicy::exponential(std::time::Duration::from_millis(250), 3),
    )
    .unwrap_err();
    server.join().unwrap();
    assert_eq!(mixed_hits.load(Ordering::SeqCst), 4);
    assert!(
        mixed_err != "DASH live manifest retries exhausted",
        "must preserve real final transport error, got: {mixed_err}"
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn dynamic_r_minus_one_skips_expired_dvr_history_before_segment_limit_while_keeping_budget_cap() {
    // 1. Long-running 24x7 stream (> 1,000,000s) with 60s DVR window must parse cleanly
    // and advance both `$Number$` and `$Time$` accurately without hitting the 1M cap.
    let xml = r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" timeShiftBufferDepth="PT60S">
        <Period start="PT0S">
            <Representation id="v" mimeType="video/mp4">
                <SegmentTemplate timescale="90000" presentationTimeOffset="900000" startNumber="10" media="seg-$Number$-$Time$.m4s">
                    <SegmentTimeline><S t="900000" d="90000" r="-1"/></SegmentTimeline>
                </SegmentTemplate>
            </Representation>
        </Period>
    </MPD>"#;
    let live_now = 1_500_000.0;
    let parsed = parse_mpd_at(xml, "https://cdn.test/live.mpd", live_now).unwrap();
    let rep = &parsed.representations[0];
    assert_eq!(rep.media.len(), 60, "60s DVR window with 1s segments");
    // First kept segment starts at 1_499_940s (end = 1_499_941s > cutoff 1_499_940s):
    // number = 10 + 1_499_940 = 1_499_950; time = 900_000 + 1_499_940 * 90_000 = 134_995_500_000.
    assert_eq!(
        rep.media.first().map(String::as_str),
        Some("https://cdn.test/seg-1499950-134995500000.m4s")
    );
    assert_eq!(
        rep.media.last().map(String::as_str),
        Some("https://cdn.test/seg-1500009-135000810000.m4s")
    );
    assert_eq!(rep.media_presentation_starts.first(), Some(&1_499_940.0));
    assert_eq!(rep.media_presentation_starts.last(), Some(&1_499_999.0));
    assert_eq!(rep.live_end, Some(1_500_000.0));

    // 2. Contrast: an oversized DVR window (> 1,000,000 retained segments) MUST still be
    // rejected by the 1,000,000 segment safety cap.
    let oversized_window_xml = r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" timeShiftBufferDepth="PT1200000S">
        <Period start="PT0S">
            <Representation id="v" mimeType="video/mp4">
                <SegmentTemplate timescale="1" startNumber="1" media="seg-$Number$.m4s">
                    <SegmentTimeline><S t="0" d="1" r="-1"/></SegmentTimeline>
                </SegmentTemplate>
            </Representation>
        </Period>
    </MPD>"#;
    let err = parse_mpd_at(
        oversized_window_xml,
        "https://cdn.test/live.mpd",
        1_500_000.0,
    )
    .unwrap_err();
    assert!(
        err.contains("DASH timeline exceeds segment limit"),
        "oversized DVR window must still fail safety cap, got: {err}"
    );

    // 3. Contrast: dynamic r="-1" without timeShiftBufferDepth over 1,000,000 segments MUST
    // also still be rejected.
    let no_dvr_xml = r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z">
        <Period start="PT0S">
            <Representation id="v" mimeType="video/mp4">
                <SegmentTemplate timescale="1" startNumber="1" media="seg-$Number$.m4s">
                    <SegmentTimeline><S t="0" d="1" r="-1"/></SegmentTimeline>
                </SegmentTemplate>
            </Representation>
        </Period>
    </MPD>"#;
    let err = parse_mpd_at(no_dvr_xml, "https://cdn.test/live.mpd", 1_500_000.0).unwrap_err();
    assert!(
        err.contains("DASH timeline exceeds segment limit"),
        "unbounded live history without DVR window must still fail safety cap, got: {err}"
    );
}

#[test]
fn dynamic_r_minus_one_dvr_budget_matches_exact_one_million_kept_boundary() {
    let make_xml = |dvr_seconds: u64| {
        format!(
            r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" timeShiftBufferDepth="PT{dvr_seconds}S">
        <Period start="PT0S">
            <Representation id="v" mimeType="video/mp4">
                <SegmentTemplate timescale="1" startNumber="1" media="$Number$.m4s">
                    <SegmentTimeline><S t="0" d="1" r="-1"/></SegmentTimeline>
                </SegmentTemplate>
            </Representation>
        </Period>
    </MPD>"#
        )
    };
    let live_now = 1_500_000.0;
    let short_base = "https://a.b/live.mpd";

    // 999,999 kept segments: accepted.
    let parsed_999999 = parse_mpd_at(&make_xml(999_999), short_base, live_now).unwrap();
    let rep = &parsed_999999.representations[0];
    assert_eq!(rep.media.len(), 999_999);
    assert_eq!(
        rep.media.first().map(String::as_str),
        Some("https://a.b/500002.m4s")
    );
    assert_eq!(
        rep.media.last().map(String::as_str),
        Some("https://a.b/1500000.m4s")
    );
    assert_eq!(rep.media_presentation_starts.first(), Some(&500_001.0));
    assert_eq!(rep.media_presentation_starts.last(), Some(&1_499_999.0));

    // 1,000,000 kept segments: exact cap must be accepted after boundary trim alignment.
    let xml_1m = make_xml(1_000_000);
    let parsed_1m = parse_mpd_at(&xml_1m, short_base, live_now).unwrap();
    let rep = &parsed_1m.representations[0];
    assert_eq!(rep.media.len(), 1_000_000);
    assert_eq!(
        rep.media.first().map(String::as_str),
        Some("https://a.b/500001.m4s")
    );
    assert_eq!(
        rep.media.last().map(String::as_str),
        Some("https://a.b/1500000.m4s")
    );
    assert_eq!(rep.media_presentation_starts.first(), Some(&500_000.0));
    assert_eq!(rep.media_presentation_starts.last(), Some(&1_499_999.0));

    // URL byte budget remains enforced at 1,000,000 kept segments.
    let url_budget_err =
        parse_mpd_with_url_budget(&xml_1m, short_base, live_now, 1024).unwrap_err();
    assert!(
        url_budget_err.contains("URL byte budget"),
        "URL byte budget must remain enforced, got: {url_budget_err}"
    );

    // 1,000,001 kept segments: rejected by the 1,000,000 segment safety cap.
    let err_over = parse_mpd_at(&make_xml(1_000_001), short_base, live_now).unwrap_err();
    assert!(
        err_over.contains("DASH timeline exceeds segment limit"),
        "1,000,001 kept segments must fail safety cap, got: {err_over}"
    );

    // All segments trimmed by DVR cutoff (0 kept segments): clean empty representation.
    let all_trimmed_xml = r#"<MPD type="dynamic" availabilityStartTime="1970-01-01T00:00:00Z" timeShiftBufferDepth="PT5S">
        <Period start="PT0S">
            <Representation id="v" mimeType="video/mp4">
                <SegmentTemplate timescale="1" startNumber="1" media="$Number$.m4s">
                    <SegmentTimeline><S t="0" d="10" r="-1"/></SegmentTimeline>
                </SegmentTemplate>
            </Representation>
        </Period>
    </MPD>"#;
    let parsed_zero = parse_mpd_at(all_trimmed_xml, short_base, 105.0).unwrap();
    assert!(parsed_zero.representations[0].media.is_empty());
}

#[test]
fn utc_timing_direct_sets_the_clock_offset_and_other_schemes_keep_the_local_clock() {
    let mpd = |scheme: &str, value: &str| {
        format!(
            r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic"><UTCTiming schemeIdUri="{scheme}" value="{value}"/></MPD>"#
        )
    };
    let offset = utc_timing_offset(
        &mpd("urn:mpeg:dash:utc:direct:2014", "2000-01-01T00:00:00.500Z"),
        "https://cdn.test/live.mpd",
        &HashMap::new(),
        "",
    );
    let expected = 946_684_800.5 - local_clock().unwrap();
    assert!((offset - expected).abs() < 5.0, "{offset} vs {expected}");
    assert_eq!(
        utc_timing_offset(
            &mpd("urn:mpeg:dash:utc:ntp:2014", "pool.ntp.org"),
            "https://cdn.test/live.mpd",
            &HashMap::new(),
            "",
        ),
        0.0
    );
    assert_eq!(
        utc_timing_offset(
            &mpd("urn:mpeg:dash:utc:direct:2014", "not a date"),
            "https://cdn.test/live.mpd",
            &HashMap::new(),
            "",
        ),
        0.0
    );
}
