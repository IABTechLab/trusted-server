//! Measure the complete snapshot path in a fresh process, including temporary allocations.

use std::mem::MaybeUninit;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use edgezero_core::body::Body;
use edgezero_core::http::header;
use serde_json::json;
use trusted_server_core::test_support::valid_posted_gpp_string;

use super::{Store, allowed_router, call, consent_update, ec_post};

#[derive(Clone, Copy, Debug)]
enum Field {
    EuV1,
    EuConsents,
    EuInterests,
    EuRestrictions,
    EuDisclosed,
    EuAllowed,
    CanadaExpress,
    CanadaImplied,
}

const FIELDS: [Field; 8] = [
    Field::EuV1,
    Field::EuConsents,
    Field::EuInterests,
    Field::EuRestrictions,
    Field::EuDisclosed,
    Field::EuAllowed,
    Field::CanadaExpress,
    Field::CanadaImplied,
];

impl Field {
    fn id(self) -> u16 {
        match self {
            Self::EuV1 => 1,
            Self::CanadaExpress | Self::CanadaImplied => 5,
            _ => 2,
        }
    }

    // Populate exactly one vendor field. Other lists are empty bitfields
    // (17 bits each), followed by a 12-bit restriction count where required.
    fn snapshot(self, length: usize, maximum: u16) -> String {
        let (header, version, offset) = match self.id() {
            1 => ("DBABY~", 1, 156),
            2 => ("DBABM~", 2, 213),
            _ => ("DBABD~", 1, 199),
        };
        let mut prefix = header.to_owned();
        let mut bits = format!("{version:06b}{}", "0".repeat(offset - 6));
        let tail = match self {
            Self::EuV1 => 0,
            Self::EuConsents | Self::CanadaExpress => 17 + 12,
            Self::EuInterests | Self::CanadaImplied => {
                bits.push_str(&"0".repeat(17));
                12
            }
            Self::EuRestrictions => {
                bits.push_str(&"0".repeat(34));
                // One publisher restriction for purpose 1, type 0.
                bits.push_str("00000000000100000100");
                0
            }
            Self::EuDisclosed | Self::EuAllowed => {
                // An empty EU v2 core uses 259 bits, padded to 33 bytes.
                prefix.push_str(&format!("C{}.", "A".repeat(43)));
                bits = if matches!(self, Self::EuDisclosed) {
                    "001"
                } else {
                    "010"
                }
                .to_owned();
                0
            }
        };
        bits.push_str(&format!("{maximum:016b}1"));
        if matches!(self, Self::EuV1) {
            bits.push('0');
        }
        let size = length - prefix.len();
        let count = (size * 6 - bits.len() - 12 - tail) / 33;
        bits.push_str(&format!("{count:012b}"));
        bits.push_str(&format!("1{:016b}{maximum:016b}", 1).repeat(count));
        bits.push_str(&"0".repeat((size * 6).next_multiple_of(8) - bits.len()));
        let bytes = bits
            .as_bytes()
            .as_chunks::<8>()
            .0
            .iter()
            .map(|byte| {
                u8::from_str_radix(std::str::from_utf8(byte).expect("should be ASCII"), 2)
                    .expect("should parse binary")
            })
            .collect::<Vec<_>>();
        let encoded = URL_SAFE_NO_PAD.encode(bytes);
        format!("{prefix}{}", &encoded[..size])
    }
}

const CHILD: &str = "POSTED_GPP_CHILD";

fn run_isolated(case: &str) -> Result<(), String> {
    // A synchronous decoder can block the executor. Enforce the deadline
    // externally and reap each child before starting the next one.
    let mut child = Command::new(std::env::current_exe().expect("should locate native tests"))
        .args(["--exact", "posted_gpp::bounded_snapshots", "--nocapture"])
        .env(CHILD, case)
        .stdout(Stdio::piped())
        .spawn()
        .expect("should launch isolated test");
    let start = Instant::now();
    while child.try_wait().expect("should poll child").is_none() {
        if start.elapsed() > Duration::from_secs(2) {
            let _ = child.kill();
            child.wait().expect("should reap isolated test");
            return Err(format!("{case} exceeded two seconds"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().expect("should read child result");
    if !output.status.success() || !String::from_utf8_lossy(&output.stdout).contains("1 passed") {
        return Err(format!("{case} failed: {output:?}"));
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn bounded_snapshots() {
    let selected = std::env::var(CHILD).ok();
    let mut failures = Vec::new();
    for field in FIELDS {
        let lengths: &[usize] = if field.id() == 2 {
            &[8192, 4102]
        } else {
            &[8192]
        };
        for &length in lengths {
            if selected.is_none() {
                // Confirm the wire layout with the dependency using tiny ranges.
                // Even the oversized EU controls must be structurally decodable.
                let control = field.snapshot(length, 4);
                let parsed = iab_gpp::v1::GPPString::parse_str(&control)
                    .expect("should parse fixture header");
                let id = *parsed
                    .section_ids()
                    .next()
                    .expect("should declare a section");
                assert_eq!(id as u16, field.id(), "should declare the intended section");
                parsed
                    .decode_section(id)
                    .expect("should decode small control ranges");
            }
            for consumer in ["validator", "ec", "consent"] {
                let case = format!("{field:?}/{length}/{consumer}");
                if let Some(selected) = &selected {
                    if selected == &case {
                        check_snapshot(field, length, consumer).await;
                        return;
                    }
                } else if let Err(failure) = run_isolated(&case) {
                    failures.push(failure);
                }
            }
        }
    }
    assert!(selected.is_none(), "should execute the requested case");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

async fn check_snapshot(field: Field, length: usize, consumer: &str) {
    let id = field.id();
    let value = field.snapshot(length, u16::MAX);
    let valid = id != 2 || length == 4102;
    assert_eq!(value.len(), length, "should fill GPP budget");
    if consumer == "validator" {
        assert_eq!(
            valid_posted_gpp_string(&value),
            valid,
            "should validate section {id} at {length}"
        );
    } else {
        let app = allowed_router(Store::default());
        let body = json!({"gppString":value,"applicableSections":[id]});
        if consumer == "ec" {
            let mut request = ec_post(None);
            *request.body_mut() = Body::from(body.to_string());
            let ec = call(&app, request).await;
            assert_eq!(
                ec.status(),
                if valid { 200 } else { 400 },
                "should handle EC section {id} at {length}"
            );
            if valid {
                assert_eq!(
                    ec.headers()[header::CACHE_CONTROL],
                    "no-store, private",
                    "should answer locally"
                );
            }
        } else {
            let consent = call(&app, consent_update(&body, None)).await;
            assert_eq!(
                consent.status(),
                if valid { 204 } else { 400 },
                "should handle consent section {id} at {length}"
            );
        }
    }
    // On Linux, `ru_maxrss` keeps the parent's peak across `posix_spawn` and
    // `execve`, so it would count the whole native suite. `VmHWM` belongs to
    // the memory map that `execve` created and counts only this child.
    let kib = if cfg!(target_os = "linux") {
        resident_peak_kib()
    } else {
        rusage_peak_kib()
    };
    assert!(
        kib > 0 && kib <= 64 * 1024,
        "should stay within 64 MiB, used {kib} KiB"
    );
}

fn resident_peak_kib() -> libc::c_long {
    std::fs::read_to_string("/proc/self/status")
        .expect("should read process status")
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|value| value.trim().strip_suffix("kB"))
        .and_then(|value| value.trim().parse().ok())
        .expect("should report peak resident memory")
}

fn rusage_peak_kib() -> libc::c_long {
    let mut usage = MaybeUninit::uninit();
    // SAFETY: getrusage initializes one rusage on success, checked before reading.
    assert_eq!(
        unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) },
        0,
        "should read child resource usage"
    );
    // SAFETY: the call above succeeded.
    let peak = unsafe { usage.assume_init() }.ru_maxrss;
    // macOS, the only other platform this module builds on, reports bytes.
    peak / 1024
}
