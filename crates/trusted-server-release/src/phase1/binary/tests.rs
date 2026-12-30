use super::*;

#[test]
fn scans_all_canaries_and_rejects_empty_or_contaminated_bytes() {
    let script = include_str!("../../../../../scripts/release/phase1-build.sh");
    let planted: BTreeSet<_> = script
        .lines()
        .filter(|line| line.starts_with("export ") || line.contains(" = "))
        .filter_map(|line| {
            let (_, marker) = line.split_once("phase1-")?;
            marker
                .contains("canary")
                .then(|| format!("phase1-{}", marker.trim_end_matches('"')))
        })
        .collect();
    assert_eq!(
        planted
            .iter()
            .map(String::as_bytes)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(SENTINELS),
        "should scan every planted release canary",
    );
    for variable in script.lines().filter_map(|line| {
        let export = line.strip_prefix("export ")?;
        let (variable, value) = export.split_once('=')?;
        (value.contains("canary")
            || matches!(
                variable,
                "TRUSTED_SERVER__RELEASE_BUILD" | "TRUSTED_SERVER__GIT_VERSION"
            ))
        .then_some(variable)
    }) {
        assert!(
            script.contains(&format!("--env {variable} ")),
            "should pass {variable} into the GNU builder",
        );
    }
    for marker in SENTINELS {
        let mut binary = vec![0];
        binary.extend_from_slice(marker);
        binary.push(255);
        let error = check_bytes(&binary).expect_err("should refuse embedded canary");
        assert!(format!("{error:?}").contains("operator configuration"));
    }
    check_bytes(b"fictional clean executable").expect("should accept clean bytes");
    let error = check_bytes(b"").expect_err("should refuse empty bytes");
    assert!(format!("{error:?}").contains("empty"));
}

fn sample_elf(machine: u8, class: u8) -> [u8; 64] {
    let mut bytes = [0; 64];
    bytes[..6].copy_from_slice(&[0x7f, b'E', b'L', b'F', class, 1]);
    bytes[18] = machine;
    bytes
}

#[test]
fn requires_wasm_or_target_matched_linux_headers_and_supported_glibc() {
    let wasm = b"\0asm\x01\0\0\0";
    check_format(wasm, WASM).expect("should recognize core wasm version one");
    for wrong in [&wasm[..7], &[0; 8], b"\0asm\x02\0\0\0"] {
        let error = check_format(wrong, WASM).expect_err("should refuse non-wasm bytes");
        assert!(format!("{error:?}").contains("wasm"));
    }
    check_format(&sample_elf(0x3e, 2), GNU).expect("should recognize the native release ELF");
    for wrong in [sample_elf(0xb7, 2), sample_elf(0x3e, 1), [0; 64]] {
        let error = check_format(&wrong, GNU).expect_err("should reject a foreign ELF");
        assert!(format!("{error:?}").contains("ELF"));
    }
    let found = check_glibc("Name: GLIBC_2.2.5\nName: GLIBC_2.34\nName: GLIBC_2.2.5")
        .expect("should accept supported GLIBC requirements");
    assert_eq!(found, BTreeSet::from(["GLIBC_2.2.5", "GLIBC_2.34"]));
    for unsupported in [
        "GLIBC_2.35",
        "GLIBC_3.0",
        "GLIBC_2.34.1",
        "GLIBC_ABI_DT_RELR",
    ] {
        let error = check_glibc(unsupported).expect_err("should refuse incompatible GLIBC");
        assert!(format!("{error:?}").contains("GLIBC"));
    }
    let error = check_format(&sample_elf(0x3e, 2), "x86_64-unknown-linux-musl")
        .expect_err("should refuse unshipped release target");
    assert!(format!("{error:?}").contains("Unsupported release target"));
}

fn set_word(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn sample_macho(cpu: u32) -> Vec<u8> {
    let mut bytes = vec![0; 56];
    for (offset, word) in [
        (0, 0xfeedfacf),
        (4, cpu),
        (16, 1),
        (20, 24),
        (32, 0x32),
        (36, 24),
        (40, 1),
        (44, 0x000d0000),
    ] {
        set_word(&mut bytes, offset, word);
    }
    bytes
}

#[test]
fn requires_both_macho_cpu_and_exact_macos_13_deployment_command() {
    let arm = sample_macho(0x0100000c);
    let intel = sample_macho(0x01000007);
    check_format(&arm, MAC_ARM).expect("should accept the arm64 native header");
    check_format(&intel, MAC_INTEL).expect("should accept the x64 native header");
    for wrong in [&arm[..40], &intel, &[0; 8]] {
        let error =
            check_format(wrong, MAC_ARM).expect_err("should reject a truncated or foreign Mach-O");
        assert!(format!("{error:?}").contains("Mach-O"));
    }
    for (offset, value) in [(40, 2), (44, 0x000e0000), (36, 16), (32, 0x24), (20, 32)] {
        let mut wrong = arm.clone();
        set_word(&mut wrong, offset, value);
        let error = check_format(&wrong, MAC_ARM)
            .expect_err("should refuse invalid macOS deployment bytes");
        assert!(format!("{error:?}").contains("macOS") || format!("{error:?}").contains("Mach-O"));
    }
    let mut duplicate = arm.clone();
    duplicate.extend_from_slice(&arm[32..]);
    set_word(&mut duplicate, 16, 2);
    set_word(&mut duplicate, 20, 48);
    let error =
        check_format(&duplicate, MAC_ARM).expect_err("should refuse duplicate deployment command");
    assert!(format!("{error:?}").contains("Invalid macOS deployment command"));
}

#[test]
fn requires_exact_cli_version_facts() {
    let source = "a".repeat(40);
    let package = "1.2.3";
    let expected = format!("ts package={package} source={source} target={GNU} variant=default");
    check_version(&format!("{expected}\n"), package, &source, GNU)
        .expect("should accept one exact version line");
    for output in [
        expected.replace(&source, "unknown"),
        expected.replace("1.2.3", "1.2.4"),
        expected.replace(GNU, MAC_ARM),
        format!("{expected} extra"),
        "ts 1.2.3".to_owned(),
    ] {
        let error = check_version(&output, package, &source, GNU)
            .expect_err("should reject incomplete or foreign version facts");
        assert!(format!("{error:?}").contains("Unexpected CLI version"));
    }
}
