use super::*;

#[test]
fn diagnostics_transfer_accepts_only_observed_stage_status_pairs() {
    for (line, expected) in [("transfer-http 200", "stage=transfer-http http=200 expected=206"),
        ("transfer-request 0", "stage=transfer-request"), ("transfer-http 429", "stage=download-http http=429"),
        ("transfer-range 206", "stage=transfer-range"), ("transfer-eof 0", "stage=transfer-eof"),
        ("transfer-io 0", "stage=transfer-io"), ("transfer-quota 0", "stage=transfer-io code=quota"),
        ("transfer-storage-full 0", "stage=transfer-io code=storage-full"),
        ("transfer-denied 0", "stage=transfer-io code=denied"), ("transfer-read-only 0", "stage=transfer-io code=read-only")] {
        let mut pipe = Pipe::default();
        for chunk in format!("NEXUS_TRANSFER_DIAGNOSTIC_V1 {line}\n").as_bytes().chunks(3) { pipe.consume(chunk); }
        assert_eq!(pipe.trail.failure().unwrap().diagnostic(), expected);
    }
    for line in ["transfer-request 403", "metadata-http 200", "transfer-http 206", "transfer-quota 200", "transfer-http 200 CANARY"] {
        assert_eq!(record(format!("NEXUS_TRANSFER_DIAGNOSTIC_V1 {line}").as_bytes()), None);
    }
}

#[test]
fn content_license_distinguishes_quota_from_http_501_and_ownership() {
    for (line, expected) in [
        (
            b"NEXUS_CONTENT_LICENSE_DIAGNOSTIC_V1 content-device-limit 200".as_slice(),
            Failure::DeviceLimit,
        ),
        (
            b"NEXUS_CONTENT_LICENSE_DIAGNOSTIC_V1 content-http 501",
            Failure::Http(501),
        ),
        (
            b"NEXUS_CONTENT_LICENSE_DIAGNOSTIC_V1 content-not-entitled 200",
            Failure::NotEntitled,
        ),
        (
            b"NEXUS_CONTENT_LICENSE_DIAGNOSTIC_V1 content-http 401",
            Failure::Http(401),
        ),
    ] {
        assert_eq!(record(line), Some(Some(expected)));
    }
    assert!(Failure::DeviceLimit
        .to_string()
        .contains("https://account.microsoft.com/devices/content"));
    assert!(Failure::Http(501)
        .to_string()
        .contains("server error (HTTP 501)"));
    assert!(Failure::NotEntitled
        .to_string()
        .contains("purchased edition"));
    for malformed in [
        b"Error: NEXUS_CONTENT_LICENSE_DIAGNOSTIC_V1 content-device-limit 200".as_slice(),
        b"NEXUS_CONTENT_LICENSE_DIAGNOSTIC_V1 content-device-limit 501",
        b"NEXUS_CONTENT_LICENSE_DIAGNOSTIC_V1 content-device-limit 200 private@example.invalid",
        b"NEXUS_CONTENT_LICENSE_DIAGNOSTIC_V1 content-http 0501",
        b"NEXUS_CONTENT_LICENSE_DIAGNOSTIC_V1 content-fabricated 200",
        b"NEXUS_CONTENT_LICENSE_DIAGNOSTIC_V1 content-device-limit 200\nother",
    ] {
        assert_eq!(record(malformed), None);
    }
}

#[test]
fn content_license_framing_ignores_partial_overlong_and_superseded_output() {
    let mut pipe = Pipe::default();
    let quota = b"NEXUS_CONTENT_LICENSE_DIAGNOSTIC_V1 content-device-limit 200";
    pipe.consume(&quota[..37]);
    assert_eq!(pipe.trail.failure(), None);
    pipe.consume(&quota[37..]);
    pipe.consume(b"\r\nprivate@example.invalid t=NEVER_SHOW\n");
    assert_eq!(pipe.trail.failure(), Some(Failure::DeviceLimit));
    pipe.consume(
        b"NEXUS_CONTENT_LICENSE_DIAGNOSTIC_V1 content-parsed 200\nLater extraction failure\n",
    );
    assert_eq!(pipe.trail.failure(), None);
    pipe.consume(&vec![b'x'; 65_536]);
    pipe.consume(quota);
    pipe.consume(b"\n");
    assert_eq!(pipe.trail.failure(), None);
    pipe.consume(quota);
    pipe.finish();
    assert_eq!(pipe.trail.failure(), Some(Failure::DeviceLimit));
    pipe.consume(&b"noise\n".repeat((TAIL_LINES - 1) as usize));
    assert_eq!(pipe.trail.failure(), Some(Failure::DeviceLimit));
    pipe.consume(b"noise\n");
    assert_eq!(pipe.trail.failure(), None);
    pipe.consume(b"NEXUS_CONTENT_LICENSE_DIAGNOSTIC_V1 content-request 0\nNEXUS_CONTENT_LICENSE_DIAGNOSTIC_V1 content-cache-used 0\n");
    assert_eq!(pipe.trail.failure(), None);
}

#[test]
fn transfer_diagnostics_report_the_stage_without_raw_backend_text() {
    let mut pipe=Pipe::default();
    pipe.consume(b"NEXUS_TRANSFER_DIAGNOSTIC_V1 metadata-http 403\n");
    assert_eq!(pipe.trail.failure(), Some(Failure::DownloadHttp(403)));
    pipe.consume(b"NEXUS_TRANSFER_DIAGNOSTIC_V1 metadata-invalid 0\n");
    assert_eq!(pipe.trail.failure(), Some(Failure::PackageMetadata));
    pipe.consume(b"NEXUS_TRANSFER_DIAGNOSTIC_V1 transfer-io 0 private-token\n");
    assert_eq!(pipe.trail.failure(), Some(Failure::PackageMetadata));
    pipe.consume(b"NEXUS_TRANSFER_DIAGNOSTIC_V1 msixvc2-unsupported 403\n");
    assert_eq!(pipe.trail.failure(), Some(Failure::PackageMetadata));
    pipe.consume(b"NEXUS_TRANSFER_DIAGNOSTIC_V1 msixvc2-unsupported 0\n");
    let failure = pipe.trail.failure().unwrap();
    assert_eq!(failure, Failure::Msixvc2Unsupported);
    assert!(failure.to_string().contains("cannot install or update it yet"));
}
