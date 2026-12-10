// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell
//! Conversion in a separate, resource-limited worker process.
//!
//! The Dhall front end (serde_dhall 0.13) takes time exponential in nesting
//! depth, even for valid input: depth 10 takes about 0.3 s and depth 14 about
//! 38 s. A thread cannot be stopped from outside, so untrusted Dhall runs in a
//! child process instead:
//!
//! * the parent enforces a wall-clock deadline and kills the child, on every
//!   platform;
//! * on Unix the child also lowers its own CPU-time limit before reading
//!   input, so it cannot outlive its budget even if the parent disappears;
//! * on Linux it lowers its address-space limit too. macOS rejects lowering
//!   `RLIMIT_AS` (`EINVAL`), so there the memory budget is not enforced.
//!
//! Any limit that ends the worker is reported as `RESOURCE_LIMIT`; a panic in
//! the worker is `WORKER_PANIC`, with the panic message. Errors from the
//! conversion itself cross the boundary unchanged.
use crate::{convert, Error, Format, Output};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// First argument that turns the `docmatrix` executable into a worker.
pub const WORKER_ARG: &str = "__convert-worker";

/// Worker exit status for a conversion error written to stderr.
const CONVERSION_ERROR: u8 = 3;
/// Exit status of a Rust process whose `main` thread panicked (unwinding).
const PANIC_EXIT: i32 = 101;
/// Longest panic summary carried into a `WORKER_PANIC` message, in bytes.
const PANIC_SUMMARY_LIMIT: usize = 512;

/// Largest worker error report the parent reads. A report can carry a key as
/// its path, and JSON escaping can grow each input byte to six, so this is
/// sized from the conversion input limit rather than equal to it.
const REPORT_LIMIT: u64 = 6 * kyq::MAX_INPUT_BYTES as u64 + 64 * 1024;

/// Resource budget for one isolated conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Wall-clock deadline enforced by the parent.
    pub wall: Duration,
    /// CPU seconds the worker may use (`RLIMIT_CPU`, all Unix targets).
    pub cpu_seconds: u64,
    /// Address space the worker may map (`RLIMIT_AS`, Linux only).
    pub address_space_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            wall: Duration::from_secs(10),
            cpu_seconds: 10,
            address_space_bytes: 2 * 1024 * 1024 * 1024,
        }
    }
}

fn format_name(format: Format) -> &'static str {
    match format {
        Format::Kyaml => "kyaml",
        Format::Json => "json",
        Format::Jcs => "jcs",
        Format::Dhall => "dhall",
    }
}

fn output_name(output: Output) -> &'static str {
    match output {
        Output::Kyaml => "kyaml",
        Output::Json => "json",
        Output::Jcs => "jcs",
    }
}

fn parse_format(name: &str) -> Option<Format> {
    Some(match name {
        "kyaml" => Format::Kyaml,
        "json" => Format::Json,
        "jcs" => Format::Jcs,
        "dhall" => Format::Dhall,
        _ => return None,
    })
}

fn parse_output(name: &str) -> Option<Output> {
    Some(match name {
        "kyaml" => Output::Kyaml,
        "json" => Output::Json,
        "jcs" => Output::Jcs,
        _ => return None,
    })
}

fn error(code: &'static str, message: impl Into<String>) -> Error {
    Error {
        code,
        message: message.into(),
        line: 1,
        column: 1,
        path: String::new(),
    }
}

/// `Error::code` is `&'static str`. Codes arriving from a worker are interned
/// so each distinct code is allocated once per process, however many errors
/// cross the boundary.
fn intern(code: &str) -> &'static str {
    static CODES: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut codes = CODES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(known) = codes.get(code) {
        return known;
    }
    let leaked: &'static str = Box::leak(code.to_owned().into_boxed_str());
    codes.insert(leaked);
    leaked
}

fn encode_error(e: &Error) -> String {
    let mut value = crate::Value::Object(Default::default());
    if let crate::Value::Object(map) = &mut value {
        map.insert("code".into(), e.code.into());
        map.insert("message".into(), e.message.clone().into());
        map.insert("line".into(), e.line.into());
        map.insert("column".into(), e.column.into());
        map.insert("path".into(), e.path.clone().into());
    }
    value.to_string()
}

fn decode_error(bytes: &[u8]) -> Option<Error> {
    // Transport decoding is not conversion: kyq's 8 MiB input limit would
    // reject a report that quotes a near-limit key, so use serde_json directly.
    let crate::Value::Object(map) = serde_json::from_slice::<crate::Value>(bytes).ok()? else {
        return None;
    };
    let text = |key: &str| map.get(key)?.as_str().map(str::to_owned);
    let number = |key: &str| usize::try_from(map.get(key)?.as_u64()?).ok();
    Some(Error {
        code: intern(&text("code")?),
        message: text("message")?,
        line: number("line")?,
        column: number("column")?,
        path: text("path")?,
    })
}

/// The bytes a pipe-reader thread collected, or why it collected none.
fn collected(joined: thread::Result<std::io::Result<Vec<u8>>>) -> Result<Vec<u8>, Error> {
    match joined {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(e)) => Err(error(
            "WORKER_OUTPUT",
            format!("cannot read worker output: {e}"),
        )),
        Err(_) => Err(error("WORKER_OUTPUT", "worker output reader panicked")),
    }
}

/// Convert `input` in a worker process started from `worker`, an executable
/// whose `main` hands [`WORKER_ARG`] invocations to [`run_worker`].
pub fn convert_isolated(
    worker: &Path,
    input: &[u8],
    from: Format,
    to: Output,
    limits: Limits,
) -> Result<Vec<u8>, Error> {
    let mut child = Command::new(worker)
        .arg(WORKER_ARG)
        .arg(format_name(from))
        .arg(output_name(to))
        .arg(limits.cpu_seconds.to_string())
        .arg(limits.address_space_bytes.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| error("WORKER_START", format!("cannot start worker: {e}")))?;
    let (Some(mut stdin), Some(mut stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error("WORKER_START", "worker pipes are unavailable"));
    };
    // Feed and drain on separate threads so a full pipe cannot deadlock the
    // parent; a broken pipe only means the worker stopped reading.
    let input = input.to_vec();
    let feeder = thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).map(|_| bytes)
    });
    let err = thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr
            .take(REPORT_LIMIT)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let deadline = Instant::now() + limits.wall;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => thread::sleep(Duration::from_millis(5)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error("WORKER_WAIT", format!("cannot wait for worker: {e}")));
            }
        }
    };
    let _ = feeder.join();
    // A failed stdout read must not pass as empty output from a successful
    // worker. An unreadable stderr only matters for an error report, which
    // then fails to decode and is reported as WORKER_PROTOCOL.
    let stdout = collected(out.join());
    let stderr = collected(err.join()).unwrap_or_default();
    let limit = || {
        error(
            "RESOURCE_LIMIT",
            format!(
                "conversion exceeded its budget ({} ms wall, {} s CPU, {} bytes address space)",
                limits.wall.as_millis(),
                limits.cpu_seconds,
                limits.address_space_bytes
            ),
        )
    };
    // `None`: the wall-clock deadline killed the worker.
    outcome(status.map(|s| s.code()), stdout, &stderr, limit)
}

/// Map how the worker ended to the caller's result. `status` is `None` when
/// the deadline killed it, else its exit code (`None` for a Unix signal).
fn outcome(
    status: Option<Option<i32>>,
    stdout: Result<Vec<u8>, Error>,
    stderr: &[u8],
    limit: impl FnOnce() -> Error,
) -> Result<Vec<u8>, Error> {
    match status {
        Some(Some(0)) => stdout,
        Some(Some(code)) if code == i32::from(CONVERSION_ERROR) => Err(decode_error(stderr)
            .unwrap_or_else(|| error("WORKER_PROTOCOL", "worker reported an unreadable error"))),
        // A panic is a defect, not a budget: report it as one.
        Some(Some(PANIC_EXIT)) => Err(error("WORKER_PANIC", panic_summary(stderr))),
        // The deadline, a signal (SIGXCPU, SIGKILL) or an allocation-failure
        // abort.
        _ => Err(limit()),
    }
}

/// The panic message from a worker's stderr: the `panicked at` line and the
/// message lines after it, up to the backtrace note, bounded in length.
fn panic_summary(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text
        .lines()
        .skip_while(|line| !line.contains("panicked at"))
        .take_while(|line| !line.starts_with("note:"))
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let mut summary = if lines.is_empty() {
        "worker panicked".to_owned()
    } else {
        lines.join(" ")
    };
    if summary.len() > PANIC_SUMMARY_LIMIT {
        let mut end = PANIC_SUMMARY_LIMIT;
        while !summary.is_char_boundary(end) {
            end -= 1;
        }
        summary.truncate(end);
        summary.push('…');
    }
    summary
}

/// Lower a resource limit to `budget` without ever raising it: a tighter
/// limit inherited from the caller is kept, and an unlimited one is replaced.
#[cfg(unix)]
fn lower_limit(resource: rlimit::Resource, name: &str, budget: u64) -> Result<(), String> {
    let (soft, hard) = resource.get().map_err(|e| format!("{name}: {e}"))?;
    let target = clamp_limit(budget, soft, hard);
    resource
        .set(target, target)
        .map_err(|e| format!("{name}: {e}"))
}

/// The limit to apply: never above the inherited soft or hard limit.
/// `rlimit::INFINITY` compares greater than any finite budget.
#[cfg(unix)]
fn clamp_limit(budget: u64, soft: u64, hard: u64) -> u64 {
    budget.min(soft).min(hard)
}

#[cfg(unix)]
fn apply_limits(cpu_seconds: u64, address_space_bytes: u64) -> Result<(), String> {
    lower_limit(rlimit::Resource::CPU, "RLIMIT_CPU", cpu_seconds)?;
    #[cfg(target_os = "linux")]
    lower_limit(rlimit::Resource::AS, "RLIMIT_AS", address_space_bytes)?;
    #[cfg(not(target_os = "linux"))]
    let _ = address_space_bytes;
    Ok(())
}

#[cfg(not(unix))]
fn apply_limits(_cpu_seconds: u64, _address_space_bytes: u64) -> Result<(), String> {
    // The parent's wall-clock deadline is the bound on this platform.
    Ok(())
}

/// Worker entry point. `args` are the arguments after [`WORKER_ARG`].
pub fn run_worker(args: &[String]) -> ExitCode {
    let fail = |e: Error| {
        let _ = std::io::stderr().write_all(encode_error(&e).as_bytes());
        ExitCode::from(CONVERSION_ERROR)
    };
    let [from, to, cpu, memory] = args else {
        return fail(error(
            "WORKER_PROTOCOL",
            "expected FROM TO CPU_SECONDS AS_BYTES",
        ));
    };
    let (Some(from), Some(to), Ok(cpu), Ok(memory)) = (
        parse_format(from),
        parse_output(to),
        cpu.parse::<u64>(),
        memory.parse::<u64>(),
    ) else {
        return fail(error("WORKER_PROTOCOL", "invalid worker arguments"));
    };
    if let Err(e) = apply_limits(cpu, memory) {
        return fail(error("WORKER_LIMITS", format!("cannot apply {e}")));
    }
    let mut input = Vec::new();
    if let Err(e) = std::io::stdin()
        .take(kyq::MAX_INPUT_BYTES as u64 + 1)
        .read_to_end(&mut input)
    {
        // Allocation failure under RLIMIT_AS surfaces here as OutOfMemory.
        let code = if e.kind() == std::io::ErrorKind::OutOfMemory {
            "RESOURCE_LIMIT"
        } else {
            "WORKER_INPUT"
        };
        return fail(error(code, e.to_string()));
    }
    match convert(&input, from, to) {
        Ok(bytes) => match std::io::stdout().lock().write_all(&bytes) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => fail(error("WORKER_OUTPUT", e.to_string())),
        },
        Err(e) => fail(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_exits_are_classified() {
        let limit = || error("RESOURCE_LIMIT", "budget");
        let ok = || Ok(b"{}".to_vec());
        assert_eq!(outcome(Some(Some(0)), ok(), b"", limit).unwrap(), b"{}");
        // Deadline kill, signal, or any other exit status: the budget.
        for status in [None, Some(None), Some(Some(134)), Some(Some(2))] {
            assert_eq!(
                outcome(status, ok(), b"", limit).unwrap_err().code,
                "RESOURCE_LIMIT"
            );
        }
        let reported = encode_error(&error("INVALID_DHALL", "bad"));
        // Only CONVERSION_ERROR carries a decodable report.
        let e = outcome(Some(Some(2)), ok(), reported.as_bytes(), limit);
        assert_eq!(e.unwrap_err().code, "RESOURCE_LIMIT");
        let e = outcome(
            Some(Some(i32::from(CONVERSION_ERROR))),
            ok(),
            reported.as_bytes(),
            limit,
        );
        assert_eq!(e.unwrap_err().code, "INVALID_DHALL");
    }

    #[test]
    fn worker_panics_are_reported_as_panics() {
        let stderr = b"\nthread '<unnamed>' panicked at src/x.rs:46:34:\nattempt to multiply with overflow\nnote: run with `RUST_BACKTRACE=1`\n";
        let e = outcome(Some(Some(PANIC_EXIT)), Ok(Vec::new()), stderr, || {
            error("RESOURCE_LIMIT", "budget")
        })
        .unwrap_err();
        assert_eq!(e.code, "WORKER_PANIC");
        assert_eq!(
            e.message,
            "thread '<unnamed>' panicked at src/x.rs:46:34: attempt to multiply with overflow"
        );
        assert_eq!(panic_summary(b""), "worker panicked");
        let long = format!("thread 'main' panicked at a:1:1:\n{}", "é".repeat(600));
        let summary = panic_summary(long.as_bytes());
        assert!(
            summary.len() <= PANIC_SUMMARY_LIMIT + '…'.len_utf8(),
            "{}",
            summary.len()
        );
        assert!(summary.ends_with('…'));
    }

    #[test]
    fn errors_cross_the_boundary_unchanged() {
        let original = Error {
            code: "BAD_ESCAPE",
            message: "line\n\t\"quoted\" \u{feff}".into(),
            line: 7,
            column: 42,
            path: "a/b~1c".into(),
        };
        let decoded = decode_error(encode_error(&original).as_bytes()).unwrap();
        assert_eq!(
            (
                decoded.code,
                decoded.message,
                decoded.line,
                decoded.column,
                decoded.path
            ),
            (
                original.code,
                original.message,
                original.line,
                original.column,
                original.path
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn limits_are_only_ever_lowered() {
        let unlimited = rlimit::INFINITY;
        assert_eq!(clamp_limit(10, unlimited, unlimited), 10);
        assert_eq!(clamp_limit(10, 5, unlimited), 5);
        assert_eq!(clamp_limit(10, 5, 7), 5);
        assert_eq!(clamp_limit(10, 20, 7), 7);
        assert_eq!(clamp_limit(3, 5, 7), 3);
    }

    #[test]
    fn reports_larger_than_the_conversion_limit_still_decode() {
        let key = "k".repeat(kyq::MAX_INPUT_BYTES);
        let report = Error {
            code: "KEY_LIMIT",
            message: "KYAML implicit keys cannot exceed 1024 characters".into(),
            line: 1,
            column: 1,
            path: key.clone(),
        };
        let encoded = encode_error(&report);
        assert!(encoded.len() > kyq::MAX_INPUT_BYTES);
        let decoded = decode_error(encoded.as_bytes()).unwrap();
        assert_eq!((decoded.code, decoded.path), ("KEY_LIMIT", key));
    }

    #[test]
    fn reader_failures_are_errors_not_empty_output() {
        assert_eq!(collected(Ok(Ok(b"{}".to_vec()))).unwrap(), b"{}");
        let read_failure = std::io::Error::other("pipe closed");
        let error = collected(Ok(Err(read_failure))).unwrap_err();
        assert_eq!(error.code, "WORKER_OUTPUT");
        assert!(error.message.contains("pipe closed"), "{}", error.message);
        let panicked: thread::Result<std::io::Result<Vec<u8>>> = Err(Box::new("reader panicked"));
        assert_eq!(collected(panicked).unwrap_err().code, "WORKER_OUTPUT");
    }

    #[test]
    fn interned_codes_are_shared() {
        let a = intern(&String::from("SOME_CODE"));
        let b = intern(&String::from("SOME_CODE"));
        assert!(std::ptr::eq(a, b));
    }

    #[test]
    fn malformed_worker_reports_are_rejected() {
        for bytes in [
            b"".as_slice(),
            b"not json",
            br#"[]"#,
            br#"{"code":"X"}"#,
            br#"{"code":1,"message":"m","line":1,"column":1,"path":""}"#,
            br#"{"code":"X","message":"m","line":-1,"column":1,"path":""}"#,
        ] {
            assert!(
                decode_error(bytes).is_none(),
                "{:?}",
                String::from_utf8_lossy(bytes)
            );
        }
    }

    #[test]
    fn names_round_trip() {
        for format in [Format::Kyaml, Format::Json, Format::Jcs, Format::Dhall] {
            assert!(matches!(
                (parse_format(format_name(format)), format),
                (Some(Format::Kyaml), Format::Kyaml)
                    | (Some(Format::Json), Format::Json)
                    | (Some(Format::Jcs), Format::Jcs)
                    | (Some(Format::Dhall), Format::Dhall)
            ));
        }
        for output in [Output::Kyaml, Output::Json, Output::Jcs] {
            assert_eq!(
                output_name(parse_output(output_name(output)).unwrap()),
                output_name(output)
            );
        }
    }

    #[test]
    fn missing_worker_is_an_error() {
        let error = convert_isolated(
            Path::new("/nonexistent/docmatrix-worker"),
            b"1",
            Format::Json,
            Output::Jcs,
            Limits::default(),
        )
        .unwrap_err();
        assert_eq!(error.code, "WORKER_START");
    }
}
