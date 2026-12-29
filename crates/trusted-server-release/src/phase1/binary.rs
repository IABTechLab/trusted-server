use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use error_stack::Report;

use crate::documents::{Role, read_bounded};
use crate::error::ReleaseError;
use crate::process::{BoundedCommand, ProcessLimits};

const WASM: &str = "wasm32-wasip1";
const GNU: &str = "x86_64-unknown-linux-gnu";
const MAC_ARM: &str = "aarch64-apple-darwin";
const MAC_INTEL: &str = "x86_64-apple-darwin";
const TOOL_OUTPUT: u64 = 8 * 1024 * 1024;

// Keep in sync with the fictional values planted by phase1-build.sh.
const SENTINELS: [&[u8]; 5] = [
    b"phase1-origin-canary.example.com",
    b"phase1-physical-store-canary",
    b"phase1-service-account-canary",
    b"phase1-secret-canary-32-characters",
    b"phase1-permission-policy-canary",
];

const GNU_RUNTIMES: [&str; 3] = [
    "debian:12-slim@sha256:7ff6ba31527b9e336162fa061746c366c4b2032f4d2cff2078bea43f78efe3f8",
    "ubuntu:22.04@sha256:0a9887931b0e38af2e3487ed39e29436b0535c4f3f52e57745baaf79d1898956",
    "registry.access.redhat.com/ubi9/ubi-minimal:9.6@sha256:34880b64c07f28f64d95737f82f891516de9a3b43583f39970f7bf8e4cfa48b7",
];

fn invalid(reason: impl fmt::Display) -> Report<ReleaseError> {
    Report::new(ReleaseError::Inspect).attach(reason.to_string())
}

pub(super) fn check_bytes(bytes: &[u8]) -> Result<(), Report<ReleaseError>> {
    if bytes.is_empty() {
        return Err(invalid("Release binary is empty"));
    }
    for marker in SENTINELS {
        if bytes.windows(marker.len()).any(|window| window == marker) {
            return Err(invalid(
                "Release binary contains planted operator configuration",
            ));
        }
    }
    Ok(())
}

/// Rejects empty binaries and release fixtures that contain deployment canaries.
///
/// # Errors
///
/// Returns an inspection error for a contaminated binary or a document error
/// when the binary cannot be safely read.
pub(crate) fn check(paths: &[PathBuf]) -> Result<(), Report<ReleaseError>> {
    for path in paths {
        let input = read_bounded(path, Role::Executable)?;
        check_bytes(&input.bytes)?;
    }
    Ok(())
}

fn word(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn check_macho(bytes: &[u8], cpu: u32) -> Result<(), Report<ReleaseError>> {
    if bytes.len() < 32 || word(bytes, 0) != Some(0xfeedfacf) || word(bytes, 4) != Some(cpu) {
        return Err(invalid("Expected target-matched 64-bit Mach-O"));
    }
    let command_count = word(bytes, 16).ok_or_else(|| invalid("Truncated Mach-O header"))? as usize;
    let command_size = word(bytes, 20).ok_or_else(|| invalid("Truncated Mach-O header"))? as usize;
    let mut commands = bytes
        .get(32..)
        .and_then(|tail| tail.get(..command_size))
        .filter(|commands| command_count <= commands.len() / 8)
        .ok_or_else(|| invalid("Truncated Mach-O commands"))?;
    let mut minimum = None;
    for _ in 0..command_count {
        let command = word(commands, 0).ok_or_else(|| invalid("Truncated Mach-O command"))?;
        let length = word(commands, 4).ok_or_else(|| invalid("Truncated Mach-O command"))? as usize;
        let (fields, remaining) = commands
            .split_at_checked(length)
            .filter(|(fields, _)| fields.len() >= 8)
            .ok_or_else(|| invalid("Invalid Mach-O command size"))?;
        // LC_BUILD_VERSION records the minimum OS for PLATFORM_MACOS.
        if command == 0x32 {
            if minimum.is_some() || fields.len() < 24 || word(fields, 8) != Some(1) {
                return Err(invalid("Invalid macOS deployment command"));
            }
            minimum = word(fields, 12);
        }
        commands = remaining;
    }
    if !commands.is_empty() || minimum != Some(0x000d0000) {
        return Err(invalid("Expected macOS minimum OS 13.0"));
    }
    Ok(())
}

fn check_format(bytes: &[u8], target: &str) -> Result<(), Report<ReleaseError>> {
    match target {
        WASM => {
            if !bytes.starts_with(b"\0asm\x01\0\0\0") {
                return Err(invalid("Invalid wasm magic or version"));
            }
        }
        GNU => {
            if !bytes.starts_with(b"\x7fELF\x02\x01") || bytes.get(18..20) != Some(&[0x3e, 0]) {
                return Err(invalid("Expected target-matched 64-bit ELF"));
            }
        }
        MAC_ARM => check_macho(bytes, 0x0100000c)?,
        MAC_INTEL => check_macho(bytes, 0x01000007)?,
        _ => return Err(invalid("Unsupported release target")),
    }
    Ok(())
}

fn check_glibc(output: &str) -> Result<BTreeSet<&str>, Report<ReleaseError>> {
    let mut versions = BTreeSet::new();
    for (offset, _) in output.match_indices("GLIBC_") {
        let tail = &output[offset..];
        let end = tail
            .find(|byte: char| !(byte.is_ascii_alphanumeric() || byte == '.' || byte == '_'))
            .unwrap_or(tail.len());
        let token = &tail[..end];
        let mut numbers = token["GLIBC_".len()..].split('.');
        let major = glibc_number(numbers.next())?;
        let minor = glibc_number(numbers.next())?;
        let patch = glibc_number(Some(numbers.next().unwrap_or("0")))?;
        if numbers.next().is_some() {
            return Err(invalid("Unknown GLIBC requirement"));
        }
        if (major, minor, patch) > (2, 34, 0) {
            return Err(invalid("GLIBC requirement exceeds 2.34"));
        }
        versions.insert(token);
    }
    Ok(versions)
}

fn glibc_number(number: Option<&str>) -> Result<u64, Report<ReleaseError>> {
    number
        .and_then(|digits| digits.parse().ok())
        .ok_or_else(|| invalid("Unknown GLIBC requirement"))
}

fn check_version(
    output: &str,
    package: &str,
    source: &str,
    target: &str,
) -> Result<(), Report<ReleaseError>> {
    let expected = format!("ts package={package} source={source} target={target} variant=default");
    if output.trim() != expected {
        return Err(invalid("Unexpected CLI version"));
    }
    success(format_args!("SUCCESS: {}", output.trim()))
}

fn success(line: fmt::Arguments<'_>) -> Result<(), Report<ReleaseError>> {
    writeln!(io::stdout().lock(), "{line}").map_err(invalid)
}

fn tool(name: &str) -> Result<PathBuf, Report<ReleaseError>> {
    let search = std::env::var_os("PATH").ok_or_else(|| invalid("Missing tool search path"))?;
    std::env::split_paths(&search)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| invalid(format!("Required release tool unavailable: {name}")))
}

fn run_child(
    program: &Path,
    working: &Path,
    arguments: impl IntoIterator<Item = OsString>,
    wall_seconds: u64,
    output_bytes: u64,
    environment: &[(&str, &OsStr)],
) -> Result<String, Report<ReleaseError>> {
    let mut command = BoundedCommand::new(
        program,
        working,
        ProcessLimits {
            wall: Duration::from_secs(wall_seconds),
            stdout_max: output_bytes,
            stderr_max: output_bytes,
        },
    )?
    .arguments(arguments);
    for (key, value) in environment {
        command = command.environment(key, value)?;
    }
    let output = command.run()?.require_success()?;
    String::from_utf8(output).map_err(invalid)
}

/// Checks final executable format and smoke-runs each native release binary.
///
/// # Errors
///
/// Returns an error for rejected bytes, incompatible loader requirements,
/// wrong CLI facts, or a failed or unbounded child process.
pub(crate) fn smoke(
    path: &Path,
    target: &str,
    source: &str,
    manifest: &Path,
) -> Result<(), Report<ReleaseError>> {
    let executable = read_bounded(path, Role::Executable)?;
    check_format(&executable.bytes, target)?;
    if target == WASM {
        return success(format_args!("SUCCESS: final-byte checks {target}"));
    }
    if source.len() != 40
        || !source
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(invalid("Invalid source commit"));
    }
    let working = std::env::current_dir().map_err(invalid)?;
    let path = fs::canonicalize(path).map_err(invalid)?;
    if target == GNU {
        let requirements = run_child(
            &tool("readelf")?,
            &working,
            [
                OsString::from("--version-info"),
                path.clone().into_os_string(),
            ],
            10,
            TOOL_OUTPUT,
            &[("LC_ALL", OsStr::new("C"))],
        )?;
        let versions = check_glibc(&requirements)?
            .into_iter()
            .collect::<Vec<_>>()
            .join(" ");
        success(format_args!(
            "SUCCESS: final-byte checks {target} {versions}"
        ))?;
    } else {
        success(format_args!(
            "SUCCESS: Mach-O target and macOS minimum OS 13.0: {target}"
        ))?;
    }
    let manifest = read_bounded(manifest, Role::Metadata)?;
    let manifest = std::str::from_utf8(&manifest.bytes).map_err(invalid)?;
    let cargo: toml::Value = toml::from_str(manifest).map_err(invalid)?;
    let package = cargo
        .get("workspace")
        .and_then(|workspace| workspace.get("package"))
        .and_then(|package| package.get("version"))
        .and_then(toml::Value::as_str)
        .ok_or_else(|| invalid("Missing Cargo workspace package version"))?;
    let version = run_child(
        &path,
        &working,
        [OsString::from("--version")],
        10,
        1024 * 1024,
        &[],
    )?;
    check_version(&version, package, source, target)?;
    if target == GNU {
        smoke_gnu_runtimes(&path, &working, package, source)?;
    }
    Ok(())
}

fn smoke_gnu_runtimes(
    binary: &Path,
    working: &Path,
    package: &str,
    source: &str,
) -> Result<(), Report<ReleaseError>> {
    let docker = tool("docker")?;
    let home = std::env::var_os("HOME").ok_or_else(|| invalid("Missing Docker home directory"))?;
    let path = std::env::var_os("PATH").ok_or_else(|| invalid("Missing Docker search path"))?;
    let docker_mount = format!("type=bind,src={},dst=/release,readonly", binary.display());
    let run = |arguments: &[&str], seconds| {
        run_child(
            &docker,
            working,
            arguments.iter().map(OsString::from),
            seconds,
            TOOL_OUTPUT,
            &[("HOME", &home), ("PATH", &path)],
        )
    };
    for reference in GNU_RUNTIMES {
        run(&["pull", reference], 180)?;
        let image = run(&["image", "inspect", "--format", "{{.Id}}", reference], 10)?;
        let image = image.trim();
        success(format_args!("Runtime image: {reference} {image}"))?;
        let output = run(
            &[
                "run",
                "--rm",
                "--network=none",
                "--read-only",
                "--cap-drop=ALL",
                "--security-opt=no-new-privileges",
                "--user=65534:65534",
                "--entrypoint=/release",
                "--mount",
                &docker_mount,
                image,
                "--version",
            ],
            10,
        )?;
        check_version(&output, package, source, GNU)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
