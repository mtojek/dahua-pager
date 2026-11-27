use pager_dahua::{
    DetectionKind, Message, MultipartReader, event_timestamp_utc_ms, human_detection,
    parse_message, smart_motion_detection,
};
use std::io::{self, Cursor, Read};

fn body(payload: &str) -> Vec<u8> {
    format!("--myboundary\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{}\r\n--myboundary--\r\n", payload.len(), payload).into_bytes()
}

#[test]
fn supplied_start_stop_and_heartbeat_are_preserved() {
    let fixture = include_bytes!("../../../fixtures/dahua-events/video-motion.multipart");
    let mut stream = MultipartReader::new(Cursor::new(fixture), "myboundary").unwrap();
    let Message::Event(start) = stream.next_message().unwrap().unwrap() else {
        panic!()
    };
    assert_eq!(start.code, "VideoMotion");
    assert_eq!(start.action, "Start");
    assert_eq!(start.channel, 1);
    assert_eq!(start.data["Name"], "Backyard 2");
    assert_eq!(start.data["UTC"], 1793211709.0);
    assert!(start.data.get("BoundingBox").is_none());
    assert_eq!(stream.next_message().unwrap(), Some(Message::Heartbeat));
    let Message::Event(stop) = stream.next_message().unwrap().unwrap() else {
        panic!()
    };
    assert_eq!(stop.action, "Stop");
    assert_eq!(stop.data["UTC"], 1793211714.0);
    assert_eq!(stop.data["RealUTC"], start.data["RealUTC"]);
    let Message::Event(other) = stream.next_message().unwrap().unwrap() else {
        panic!()
    };
    assert_eq!(other.channel, 5);
    assert!(stream.next_message().unwrap().is_none());
}

struct Fragments(Cursor<Vec<u8>>);
impl Read for Fragments {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let len = out.len().min(1);
        self.0.read(&mut out[..len])
    }
}

#[test]
fn arbitrary_network_fragmentation_and_utf8_byte_lengths() {
    let payload = "Code=VideoMotion;action=Start;index=0;data={\"Name\":\"Backyard; wejście\"}";
    let mut stream =
        MultipartReader::new(Fragments(Cursor::new(body(payload))), "myboundary").unwrap();
    let Message::Event(event) = stream.next_message().unwrap().unwrap() else {
        panic!()
    };
    assert_eq!(event.data["Name"], "Backyard; wejście");
    assert!(stream.next_message().unwrap().is_none());
}

#[test]
fn unknown_event_types_and_optional_data_are_not_discarded() {
    let Message::Event(event) = parse_message(b"Code=NewType;action=Pulse;index=5").unwrap() else {
        panic!()
    };
    assert_eq!(event.code, "NewType");
    assert!(event.data.is_null());
}

#[test]
fn event_timestamp_uses_utc_then_real_utc_and_rejects_invalid_values() {
    let fractional = parse_message(
        br#"Code=VideoMotion;action=Start;index=1;data={"UTC":1793211709.25,"RealUTC":1793211709}"#,
    )
    .unwrap();
    let Message::Event(fractional) = fractional else {
        panic!()
    };
    assert_eq!(event_timestamp_utc_ms(&fractional), Some(1_793_211_709_250));

    let real_utc = parse_message(
        br#"Code=VideoMotion;action=Start;index=1;data={"UTC":0,"RealUTC":1793211709}"#,
    )
    .unwrap();
    let Message::Event(real_utc) = real_utc else {
        panic!()
    };
    assert_eq!(event_timestamp_utc_ms(&real_utc), Some(1_793_211_709_000));

    let invalid = parse_message(
        br#"Code=VideoMotion;action=Start;index=1;data={"UTC":-1,"RealUTC":"invalid"}"#,
    )
    .unwrap();
    let Message::Event(invalid) = invalid else {
        panic!()
    };
    assert_eq!(event_timestamp_utc_ms(&invalid), None);

    let overflow =
        parse_message(br#"Code=VideoMotion;action=Start;index=1;data={"UTC":18446744073709552}"#)
            .unwrap();
    let Message::Event(overflow) = overflow else {
        panic!()
    };
    assert_eq!(event_timestamp_utc_ms(&overflow), None);
}

#[test]
fn malformed_events_fail_instead_of_inventing_camera_or_geometry() {
    for bad in [
        "Code=x;action=Start",
        "Code=x;action=Start;index=-1",
        "Code=x;action=Start;index=no",
        "Code=x;action=Start;index=0;data={",
        "Code=x;Code=y;action=Start;index=0",
    ] {
        assert!(parse_message(bad.as_bytes()).is_err(), "{bad}");
    }
}

#[test]
fn human_detection_extracts_only_valid_start_rectangles() {
    let event = parse_message(
        br#"Code=SmartMotionHuman;action=Start;index=3;data={"LocaleTime":"2026-10-28 19:38:27","object":[{"HumamID":82251,"Rect":[3232,1792,4024,4608]}]}"#,
    )
    .unwrap();
    let Message::Event(event) = event else {
        panic!()
    };
    assert_eq!(
        human_detection(&event),
        Some((
            vec![[3232, 1792, 4024, 4608]],
            "2026-10-28 19:38:27".to_owned()
        ))
    );

    let stop = parse_message(
        br#"Code=SmartMotionHuman;action=Stop;index=3;data={"LocaleTime":"2026-10-28 19:38:37","object":[{"Rect":[2856,6144,3848,8096]}]}"#,
    )
    .unwrap();
    let Message::Event(stop) = stop else { panic!() };
    assert_eq!(human_detection(&stop), None);

    for geometry in [
        "[3232,1792,3232,4608]",
        "[3232,1792,4024,8193]",
        "[-1,1792,4024,4608]",
        "[3232,1792,4024]",
    ] {
        let payload = format!(
            "Code=SmartMotionHuman;action=Start;index=3;data={{\"LocaleTime\":\"t\",\"object\":[{{\"Rect\":{geometry}}}]}}"
        );
        let Message::Event(event) = parse_message(payload.as_bytes()).unwrap() else {
            panic!()
        };
        assert_eq!(human_detection(&event), None, "{geometry}");
    }
}

#[test]
fn vehicle_detection_extracts_start_rectangles_and_ignores_stop() {
    let start = parse_message(
        br#"Code=SmartMotionVehicle;action=Start;index=1;data={"EventID":133067,"LocaleTime":"2026-11-27 08:47:12","object":[{"Rect":[5424,64,6504,1232],"VehicleID":183262}]}"#,
    )
    .unwrap();
    let Message::Event(start) = start else {
        panic!()
    };
    assert_eq!(
        smart_motion_detection(&start),
        Some((
            vec![[5424, 64, 6504, 1232]],
            "2026-11-27 08:47:12".to_owned(),
            DetectionKind::Vehicle,
        ))
    );
    assert_eq!(human_detection(&start), None);

    let stop = parse_message(
        br#"Code=SmartMotionVehicle;action=Stop;index=1;data={"EventID":133067,"LocaleTime":"2026-11-27 08:47:12","object":[{"Rect":[5424,64,6504,1232],"VehicleID":183262}]}"#,
    )
    .unwrap();
    let Message::Event(stop) = stop else { panic!() };
    assert_eq!(smart_motion_detection(&stop), None);
}

#[test]
fn unbounded_or_ambiguous_parts_are_rejected() {
    for headers in [
        "Content-Length: 999999999",
        "Content-Length: 3\r\nContent-Length: 3",
        "Content-Length: nope",
        "Content-Type: text/plain",
    ] {
        let raw = format!("--myboundary\r\n{headers}\r\n\r\nHeartbeat\r\n");
        let mut stream = MultipartReader::new(Cursor::new(raw), "myboundary").unwrap();
        assert!(stream.next_message().is_err());
    }
}

#[test]
fn truncated_payload_and_unclosed_stream_are_errors() {
    for raw in [
        "--myboundary\r\nContent-Length: 9\r\n\r\nHear",
        "--myboundary\r\nContent-Length: 9\r\n\r\nHeartbeat\r\n",
    ] {
        let mut stream = MultipartReader::new(Cursor::new(raw), "myboundary").unwrap();
        if raw.ends_with("Heartbeat\r\n") {
            assert_eq!(stream.next_message().unwrap(), Some(Message::Heartbeat));
        }
        assert!(stream.next_message().is_err());
    }
}

#[test]
fn oversized_headers_are_bounded() {
    let raw = format!("--myboundary\r\nX: {}\r\n", "x".repeat(20_000));
    let mut stream = MultipartReader::new(Cursor::new(raw), "myboundary").unwrap();
    assert!(stream.next_message().is_err());
}
