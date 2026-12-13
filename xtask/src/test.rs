//! `cargo xtask test`: boots the kernel and the test kernels in QEMU and
//! checks what they do.
//!
//! Each test case boots one kernel without a display and reads the serial
//! port from QEMU's standard output. A case passes when:
//!
//! - [`Expect::Output`]: the serial output contains every expected text and
//!   none of the forbidden ones. These kernels halt or wait for interrupts at
//!   the end, so the runner stops QEMU once the expected texts are there.
//! - [`Expect::Exit`]: QEMU exits with the expected status. Test kernels end
//!   QEMU through the `isa-debug-exit` device.
//!
//! The test kernels are the files in `kernel/tests/`.
//!
//! `cargo xtask check-image` uses the same runner to boot an ISO image and
//! check it like the `boot` case.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitCode, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use crate::qemu::{self, Drive};
use crate::{Layout, cargo, make_boot_dir};

/// How long one test case may run. The boot takes a few seconds, so this
/// leaves room for slow machines without hardware acceleration.
const TIMEOUT: Duration = Duration::from_secs(120);

/// The QEMU exit status when a test kernel reports success, as defined by
/// `ferux_core::qemu::Outcome::Success`.
const EXIT_SUCCESS: i32 = 33;

/// The QEMU exit status when a test kernel reports a failure, as defined by
/// `ferux_core::qemu::Outcome::Failure`.
const EXIT_FAILURE: i32 = 35;

/// The QEMU options that every test case adds: no window, and the
/// `isa-debug-exit` device at I/O port `0xF4`.
const QEMU_TEST_ARGS: &[&str] = &[
    "-display",
    "none",
    "-device",
    "isa-debug-exit,iobase=0xf4,iosize=0x01",
];

/// The kernel that a test case boots.
#[derive(Clone, Copy, Debug)]
enum Kernel {
    /// The Ferux kernel itself.
    Main,
    /// A test kernel from `kernel/tests/<name>.rs`.
    Test(&'static str),
}

/// What a test case expects.
#[derive(Clone, Copy, Debug)]
enum Expect {
    /// The serial output contains every text of `texts` and none of
    /// `forbidden`.
    Output {
        texts: &'static [&'static str],
        forbidden: &'static [&'static str],
    },
    /// QEMU exits with this status.
    Exit(i32),
}

/// One test case.
struct Case {
    name: &'static str,
    kernel: Kernel,
    expect: Expect,
}

/// What the Ferux kernel must print when it boots.
const BOOT: Expect = Expect::Output {
    texts: &[
        "[INFO ] Ferux ",
        "[INFO ] Screen: ",
        "[INFO ] GDT and TSS loaded",
        "[INFO ] IDT loaded",
        "[INFO ] Kernel stack guard page unmapped",
        "[INFO ] Memory map: ",
        "[INFO ] Timer: PIT at 99.998 Hz (100 Hz requested)",
        "[INFO ] Interrupts enabled",
        "[INFO ] Nothing more to do yet. Waiting for interrupts.",
    ],
    forbidden: &["[ERROR]", "[WARN ]", "KERNEL PANIC"],
};

/// What a test kernel must print when a CPU exception stops it: the first
/// line of the report after `CPU exception: `, any `more` texts, the kernel
/// selectors, and every register with the value that
/// `ferux_core::cpu::trigger::PATTERNS` gave it.
macro_rules! exception_report {
    ($first:literal, [$($more:literal),*], forbidden: $forbidden:expr) => {
        Expect::Output {
            texts: &[
                concat!("KERNEL PANIC: CPU exception: ", $first, "\n"),
                $($more,)*
                " CS=0x0000000000000008 RFLAGS=0x",
                " SS=0x0000000000000010\n",
                "  RAX=0x1111111111111111 RBX=0x2222222222222222 RCX=0x3333333333333333\n",
                "  RDX=0x4444444444444444 RSI=0x5555555555555555 RDI=0x6666666666666666\n",
                "  RBP=0x7777777777777777 R8 =0x8888888888888888 R9 =0x9999999999999999\n",
                "  R10=0xaaaaaaaaaaaaaaaa R11=0xbbbbbbbbbbbbbbbb R12=0xcccccccccccccccc\n",
                "  R13=0xdddddddddddddddd R14=0xeeeeeeeeeeeeeeee R15=0xffffffffffffffff\n",
                "  at ",
                "idt.rs:",
            ],
            forbidden: $forbidden,
        }
    };
}

/// What a test kernel must print when it overflows the kernel stack: a double
/// fault report that names the overflow, with CR2 in the guard page.
const STACK_OVERFLOW: Expect = Expect::Output {
    texts: &[
        concat!(
            "KERNEL PANIC: CPU exception: double fault (vector 8), error code 0x0\n",
            "  kernel stack overflow: CR2 is in the guard page\n",
            "  CR2=0x",
        ),
        "  at ",
        "idt.rs:",
    ],
    forbidden: &[],
};

const CASES: &[Case] = &[
    Case {
        name: "boot",
        kernel: Kernel::Main,
        expect: BOOT,
    },
    Case {
        name: "panic",
        kernel: Kernel::Test("panic"),
        expect: Expect::Output {
            texts: &["KERNEL PANIC: test panic 42\n", "  at ", "panic.rs:"],
            forbidden: &[],
        },
    },
    Case {
        name: "panic_serial_lock",
        kernel: Kernel::Test("panic_serial_lock"),
        expect: Expect::Output {
            texts: &[
                "KERNEL PANIC: panic while the serial lock is held\n",
                "  at ",
                "panic_serial_lock.rs:",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "panic_console_lock",
        kernel: Kernel::Test("panic_console_lock"),
        expect: Expect::Output {
            texts: &[
                "[INFO ] shown on serial\n",
                "KERNEL PANIC: panic while the console lock is held\n",
                "  at ",
                "panic_console_lock.rs:",
            ],
            forbidden: &[],
        },
    },
    Case {
        name: "gdt",
        kernel: Kernel::Test("gdt"),
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "breakpoint",
        kernel: Kernel::Test("breakpoint"),
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "divide_error",
        kernel: Kernel::Test("divide_error"),
        expect: exception_report!("divide error (vector 0)", [], forbidden: &["CR2="]),
    },
    Case {
        name: "invalid_opcode",
        kernel: Kernel::Test("invalid_opcode"),
        expect: exception_report!("invalid opcode (vector 6)", [], forbidden: &["CR2="]),
    },
    Case {
        name: "general_protection_fault",
        kernel: Kernel::Test("general_protection_fault"),
        expect: exception_report!(
            "general protection fault (vector 13), error code 0x0",
            [],
            forbidden: &["CR2="]
        ),
    },
    Case {
        name: "page_fault",
        kernel: Kernel::Test("page_fault"),
        expect: exception_report!(
            "page fault (vector 14), error code 0x0",
            ["  CR2=0xffffffffffffffff\n"],
            forbidden: &[]
        ),
    },
    Case {
        name: "device_page",
        kernel: Kernel::Test("device_page"),
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "guard_page",
        kernel: Kernel::Test("guard_page"),
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "stack_overflow",
        kernel: Kernel::Test("stack_overflow"),
        expect: STACK_OVERFLOW,
    },
    Case {
        name: "stack_probe",
        kernel: Kernel::Test("stack_probe"),
        expect: STACK_OVERFLOW,
    },
    Case {
        name: "lock_interrupts",
        kernel: Kernel::Test("lock_interrupts"),
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "timer_ticks",
        kernel: Kernel::Test("timer_ticks"),
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "timer_log",
        kernel: Kernel::Test("timer_log"),
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    // The runner checks itself: a kernel that reports success must give the
    // success status, and one that reports failure the failure status.
    Case {
        name: "runner_pass",
        kernel: Kernel::Test("runner_pass"),
        expect: Expect::Exit(EXIT_SUCCESS),
    },
    Case {
        name: "runner_fail",
        kernel: Kernel::Test("runner_fail"),
        expect: Expect::Exit(EXIT_FAILURE),
    },
];

/// Runs every test case. The kernel itself must already be built.
pub fn run(layout: &Layout) -> Result<ExitCode, String> {
    let tests = build_test_kernels(layout)?;
    println!();
    println!("Running {} test cases in QEMU", CASES.len());
    let mut failed = Vec::new();
    for case in CASES {
        let kernel = match case.kernel {
            Kernel::Main => layout.kernel(),
            Kernel::Test(name) => tests
                .get(name)
                .cloned()
                .ok_or_else(|| format!("Cargo did not report the test kernel `{name}`"))?,
        };
        let boot_dir = format!("test-boot/{}", case.name);
        make_boot_dir(layout, &layout.target.join(&boot_dir), &kernel)?;
        let started = Instant::now();
        let run = run_case(layout, case.expect, &Drive::BootDir(&boot_dir))?;
        if !report(case.name, case.expect, &run, started) {
            failed.push(case.name);
        }
    }
    println!();
    if failed.is_empty() {
        println!("All {} test cases passed.", CASES.len());
        Ok(ExitCode::SUCCESS)
    } else {
        println!(
            "{} of {} test cases failed: {}",
            failed.len(),
            CASES.len(),
            failed.join(", ")
        );
        Ok(ExitCode::FAILURE)
    }
}

/// Boots the ISO image `image` and checks that the kernel boots as in the
/// `boot` test case.
pub fn check_image(layout: &Layout, image: &Path) -> Result<ExitCode, String> {
    if !image.is_file() {
        return Err(format!("the image {} does not exist", image.display()));
    }
    println!("Booting {} in QEMU", image.display());
    let started = Instant::now();
    let run = run_case(layout, BOOT, &Drive::Cdrom(image))?;
    Ok(if report("image", BOOT, &run, started) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Prints the result of a test case that started at `started`. On a failure,
/// also prints the end of the output. Returns whether the case passed.
fn report(name: &str, expect: Expect, run: &Run, started: Instant) -> bool {
    let seconds = started.elapsed().as_secs_f32();
    match judge(expect, run) {
        Ok(()) => {
            println!("test {name} ... ok ({seconds:.1} s)");
            true
        }
        Err(reason) => {
            println!("test {name} ... FAILED ({seconds:.1} s): {reason}");
            print_tail("serial output", &run.serial);
            print_tail("QEMU messages", &run.stderr);
            false
        }
    }
}

/// Builds the test kernels and returns the path of each, by name.
fn build_test_kernels(layout: &Layout) -> Result<HashMap<String, PathBuf>, String> {
    println!("Building the test kernels");
    let mut args = vec![
        "test",
        "--package",
        "kernel",
        "--no-run",
        "--message-format=json-render-diagnostics",
    ];
    for case in CASES {
        if let Kernel::Test(name) = case.kernel {
            args.extend(["--test", name]);
        }
    }
    let output = cargo(layout, &args)
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("could not start `cargo test`: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "`cargo test` could not build the test kernels ({})",
            output.status
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout.lines().filter_map(test_executable).collect())
}

/// Reads one line of Cargo's JSON messages. Returns the target name and the
/// executable if the line reports a built test target.
fn test_executable(line: &str) -> Option<(String, PathBuf)> {
    if json_string(line, "reason")? != "compiler-artifact" {
        return None;
    }
    let target = &line[line.find("\"target\":{")?..];
    if !target.contains("\"kind\":[\"test\"]") {
        return None;
    }
    let name = json_string(target, "name")?;
    let executable = json_string(line, "executable")?;
    Some((name, PathBuf::from(executable)))
}

/// Returns the first string value of `"key":` in a line of JSON. Handles the
/// escapes that Cargo writes in names and paths.
fn json_string(json: &str, key: &str) -> Option<String> {
    let start = json.find(&format!("\"{key}\":\""))? + key.len() + 4;
    let mut value = String::new();
    let mut chars = json[start..].chars();
    loop {
        match chars.next()? {
            '"' => return Some(value),
            '\\' => match chars.next()? {
                'n' => value.push('\n'),
                't' => value.push('\t'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    value.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                }
                other => value.push(other),
            },
            c => value.push(c),
        }
    }
}

/// What happened when a test case ran.
#[derive(Debug, Default)]
struct Run {
    /// The serial output.
    serial: String,
    /// QEMU's own messages.
    stderr: String,
    /// QEMU's exit status, if QEMU exited by itself.
    status: Option<i32>,
    /// Whether the runner stopped QEMU because the time ran out.
    timed_out: bool,
}

/// Boots `drive` in QEMU and collects what happened. Stops QEMU early once
/// the output that `expect` asks for is there.
fn run_case(layout: &Layout, expect: Expect, drive: &Drive<'_>) -> Result<Run, String> {
    let (mut command, _) = qemu::command(layout, drive)?;
    command
        .args(QEMU_TEST_ARGS)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| qemu::start_error(&command, &e))?;

    let (sender, receiver) = mpsc::channel();
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let reader = thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(count @ 1..) = stdout.read(&mut buffer) {
            if sender.send(buffer[..count].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let stderr_reader = thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stderr.read_to_end(&mut text);
        text
    });

    let mut run = Run::default();
    let mut serial = Vec::new();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(chunk) => serial.extend(chunk),
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
        }
        if let Expect::Output { texts, .. } = expect {
            let text = String::from_utf8_lossy(&serial).replace("\r\n", "\n");
            if texts.iter().all(|t| text.contains(t)) {
                // The kernel halts or waits after its last line. Give it a
                // moment to write anything forbidden, such as the report of a
                // fatal interrupt, then stop QEMU.
                thread::sleep(Duration::from_millis(500));
                stop(&mut child)?;
                break;
            }
        }
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            run.status = status.code();
            break;
        }
        if Instant::now() > deadline {
            run.timed_out = true;
            stop(&mut child)?;
            break;
        }
    }
    let _ = reader.join();
    serial.extend(receiver.try_iter().flatten());
    run.serial = String::from_utf8_lossy(&serial).replace("\r\n", "\n");
    run.stderr = String::from_utf8_lossy(&stderr_reader.join().unwrap_or_default()).into_owned();
    Ok(run)
}

/// Stops QEMU and waits until it has exited.
fn stop(child: &mut Child) -> Result<(), String> {
    child
        .kill()
        .and_then(|()| child.wait())
        .map(|_| ())
        .map_err(|e| format!("could not stop QEMU: {e}"))
}

/// Checks a run against what its case expects.
fn judge(expect: Expect, run: &Run) -> Result<(), String> {
    let ending = if run.timed_out {
        format!("stopped after {} s", TIMEOUT.as_secs())
    } else {
        match run.status {
            Some(status) => format!("QEMU exited with status {status}"),
            None => "QEMU was stopped".to_string(),
        }
    };
    match expect {
        Expect::Output { texts, forbidden } => {
            if let Some(text) = texts.iter().find(|t| !run.serial.contains(*t)) {
                return Err(format!("no `{}` on serial ({ending})", text.trim_end()));
            }
            if let Some(text) = forbidden.iter().find(|t| run.serial.contains(*t)) {
                return Err(format!("unexpected `{text}` on serial"));
            }
            Ok(())
        }
        Expect::Exit(expected) if run.status == Some(expected) => Ok(()),
        Expect::Exit(expected) => Err(format!("expected exit status {expected}, but {ending}")),
    }
}

/// Prints the last lines of `text`, without terminal escape sequences.
fn print_tail(title: &str, text: &str) {
    let clean = strip_escapes(text);
    let lines: Vec<&str> = clean.lines().collect();
    if lines.is_empty() {
        return;
    }
    println!("--- {title}, last lines:");
    for line in &lines[lines.len().saturating_sub(30)..] {
        println!("  {line}");
    }
}

/// Removes ANSI escape sequences, such as the colors and screen commands
/// that Limine writes to the serial port.
fn strip_escapes(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            clean.push(c);
            continue;
        }
        // A control sequence: ESC `[`, parameters, then a final letter.
        if chars.next() == Some('[') {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        }
    }
    clean
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(texts: &'static [&'static str], forbidden: &'static [&'static str]) -> Expect {
        Expect::Output { texts, forbidden }
    }

    fn run(serial: &str, status: Option<i32>) -> Run {
        Run {
            serial: serial.to_string(),
            status,
            ..Run::default()
        }
    }

    #[test]
    fn output_passes_when_every_text_is_there() {
        let expect = output(&["booting", "Halting"], &["ERROR"]);
        assert!(judge(expect, &run("booting\nHalting\n", None)).is_ok());
    }

    #[test]
    fn output_fails_when_a_text_is_missing() {
        let expect = output(&["booting", "Halting"], &[]);
        let timed_out = Run {
            timed_out: true,
            ..run("booting\n", None)
        };
        let error = judge(expect, &timed_out).unwrap_err();
        assert!(error.contains("`Halting`") && error.contains("stopped after"));
    }

    #[test]
    fn output_fails_on_a_forbidden_text() {
        let expect = output(&["Halting"], &["[ERROR]"]);
        assert!(judge(expect, &run("[ERROR] x\nHalting\n", None)).is_err());
    }

    #[test]
    fn exit_must_match_the_expected_status() {
        assert!(judge(Expect::Exit(EXIT_SUCCESS), &run("", Some(33))).is_ok());
        assert!(judge(Expect::Exit(EXIT_SUCCESS), &run("", Some(35))).is_err());
        assert!(judge(Expect::Exit(EXIT_FAILURE), &run("", Some(35))).is_ok());
        assert!(judge(Expect::Exit(EXIT_SUCCESS), &run("", None)).is_err());
    }

    #[test]
    fn reads_test_executables_from_cargo_messages() {
        let line = r#"{"reason":"compiler-artifact","package_id":"path+file:///x/kernel#0.0.0","manifest_path":"C:\\x\\kernel\\Cargo.toml","target":{"kind":["test"],"crate_types":["bin"],"name":"panic","src_path":"/x/kernel/tests/panic.rs"},"executable":"C:\\x\\target\\deps\\panic-1a2b","fresh":true}"#;
        let (name, path) = test_executable(line).unwrap();
        assert_eq!(name, "panic");
        assert_eq!(path, PathBuf::from(r"C:\x\target\deps\panic-1a2b"));
    }

    #[test]
    fn ignores_other_cargo_messages() {
        let library = r#"{"reason":"compiler-artifact","target":{"kind":["lib"],"name":"kernel"},"executable":null}"#;
        let finished = r#"{"reason":"build-finished","success":true}"#;
        assert!(test_executable(library).is_none());
        assert!(test_executable(finished).is_none());
    }

    #[test]
    fn json_strings_are_unescaped() {
        assert_eq!(
            json_string(r#"{"a":"x\"y\\z\u00e9"}"#, "a").as_deref(),
            Some("x\"y\\zé")
        );
    }

    #[test]
    fn escapes_are_removed() {
        assert_eq!(strip_escapes("\u{1b}[2J\u{1b}[0;31mred\u{1b}[0m."), "red.");
    }

    #[test]
    fn every_case_has_a_unique_name() {
        let mut names: Vec<_> = CASES.iter().map(|case| case.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), CASES.len());
    }
}
