//! Tests for searching a single large file in parallel.

use std::process::Stdio;

use crate::util::{Dir, TestCommand};

/// Big enough to be split into several chunks.
fn haystack() -> Vec<u8> {
    let mut data = vec![];
    for i in 0..120_000 {
        match i % 1000 {
            0 => data.extend_from_slice(b"Sherlock Holmes\r\n"),
            1 => data.extend_from_slice("café Holmes\n".as_bytes()),
            2 => data.push(b'\n'),
            _ => {
                let line = format!("line {i} with some filler text\n");
                data.extend_from_slice(line.as_bytes());
            }
        }
    }
    // A line longer than a chunk.
    data.extend(std::iter::repeat_n(b'x', 3 << 19));
    data.extend_from_slice(b" Holmes\nHolmes, with no final newline");
    data
}

/// Run `rg --debug -j4` with the arguments given, and say whether the file was
/// searched in parallel. The output must be the same as with `-j1`.
fn run(dir: &Dir, args: &[&str]) -> bool {
    let mut serial: TestCommand = dir.command();
    let serial = serial.arg("-j1").args(args).raw_output();
    let mut parallel: TestCommand = dir.command();
    let parallel = parallel.args(["--debug", "-j4"]).args(args).raw_output();

    let stderr = String::from_utf8_lossy(&parallel.stderr);
    assert_eq!(serial.status.code(), parallel.status.code(), "{args:?}");
    assert!(
        serial.stdout == parallel.stdout,
        "output differs from -j1 for {args:?}"
    );
    stderr.contains(" chunks with ")
}

rgtest!(same_output_as_serial, |dir: Dir, _: TestCommand| {
    dir.create_bytes("hay", &haystack());
    let flags: &[&[&str]] = &[
        &[],
        &["-n"],
        &["-n", "-b"],
        &["-i"],
        &["-w"],
        &["-v", "-n"],
        &["-o", "-n", "--column"],
        &["--vimgrep"],
        &["--color=always", "-n"],
        &["--heading", "-n"],
        &["--crlf", "-n"],
        &["-H", "-r", "X"],
        &["--trim", "-M", "20"],
    ];
    for flags in flags {
        for pattern in ["Holmes", "Holmes$", "^$", "no such thing"] {
            let args = [flags, &["-e", pattern, "hay"][..]].concat();
            assert_eq!(cfg!(unix), run(&dir, &args), "{args:?}");
        }
    }
});

rgtest!(serial_when_not_line_by_line, |dir: Dir, _: TestCommand| {
    dir.create_bytes("hay", &haystack());
    let flags: &[&[&str]] = &[
        &["-c"],
        &["--count-matches"],
        &["-l"],
        &["--files-without-match"],
        &["-q"],
        &["-m", "1"],
        &["-C", "1"],
        &["-A", "1"],
        &["-B", "1"],
        &["--passthru"],
        &["-U"],
        &["--null-data"],
        &["--stop-on-nonmatch"],
        &["--max-bytes", "100"],
        &["-E", "utf-8"],
        &["-E", "none"],
        &["-z"],
        &["--sort", "path"],
        &["--heading", "-H"],
    ];
    for flags in flags {
        let args = [flags, &["Holmes", "hay"][..]].concat();
        assert!(!run(&dir, &args), "{args:?}");
    }
});

rgtest!(serial_for_unsuitable_input, |dir: Dir, _: TestCommand| {
    let hay = haystack();
    dir.create_bytes("hay", &hay);
    dir.create_bytes("small", b"Sherlock Holmes\n");
    dir.create_bytes("nul", &[&hay[..], b"\nHolmes\0\n"].concat());
    dir.create_bytes("bom", &[b"\xEF\xBB\xBF", &hay[..]].concat());
    let utf16: Vec<u8> = std::iter::once(0xFEFF)
        .chain("Sherlock Holmes\n".repeat(100_000).encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    dir.create_bytes("utf16", &utf16);

    for file in ["small", "nul", "bom", "utf16"] {
        assert!(!run(&dir, &["Holmes", file]), "{file}");
    }
    // More than one path.
    assert!(!run(&dir, &["--sort", "path", "Holmes", "hay", "small"]));
});

rgtest!(serial_when_one_thread_requested, |dir: Dir, _: TestCommand| {
    dir.create_bytes("hay", &haystack());
    let mut cmd = dir.command();
    cmd.env("RIPGREP_THREADS", "1").args(["--debug", "Holmes", "hay"]);
    let stderr = cmd.output().stderr;
    assert!(!String::from_utf8_lossy(&stderr).contains(" chunks with "));
});

rgtest!(broken_pipe_is_not_an_error, |dir: Dir, _: TestCommand| {
    dir.create_bytes("hay", &haystack());
    let mut cmd = dir.command();
    cmd.args(["-j4", "", "hay"]);
    let mut child = cmd
        .cmd()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Close the pipe while there is still output to be written.
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{:?}", output.status);
    assert_eq!("", String::from_utf8_lossy(&output.stderr));
});
