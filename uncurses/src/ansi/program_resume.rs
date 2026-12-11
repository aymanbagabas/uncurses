//! Program resume reports through OSC 7577.
//!
//! A report tells the terminal which command brings the program back after
//! the terminal restarts. The terminal decides whether to store the record
//! and whether to run it. A clear report removes the record.
//!
//! Writers use `ESC ] 7577 ; pairs ESC \`. Each `argv` element and the `cwd`
//! are standard base64 of UTF-8. The final `mac` key is the SHA-256 hash of
//! the body before `:mac=`, one `:`, and the token from [`TOKEN_ENV`]. The
//! token never appears in the output.
//!
//! Support is present when [`TOKEN_ENV`] is set. The protocol has no query.
//!
//! See the [protocol specification](https://www.superlogical.com/rex/docs/build/program-resume).

use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::{Component, Path};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};

/// Environment variable that holds the terminal's OSC 7577 token.
///
/// A program that reports should remove it from the environment of the
/// programs it starts, for example with
/// [`Command::env_remove`](std::process::Command::env_remove).
pub const TOKEN_ENV: &str = "OSC7577_TOKEN";

/// Largest complete sequence, in bytes, that every supporting terminal
/// accepts.
pub const MAX_SEQUENCE_LEN: usize = 2048;

/// Largest number of `argv` elements that every supporting terminal accepts.
pub const MAX_ARGV: usize = 64;

/// A resume command, with borrowed text.
///
/// The writer validates the command before any output. Callers supply plain
/// UTF-8, not base64.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgramResume<'a> {
    /// The command and its arguments. The first element is a bare command
    /// name that does not start with `-`, or an absolute path for the host
    /// platform. The terminal
    /// looks up a bare name on `PATH` when it resumes the program. Later
    /// elements can be empty. No element can contain a control character.
    pub argv: &'a [&'a str],
    /// Optional working directory for the resumed command, as an absolute
    /// path for the host platform.
    pub cwd: Option<&'a str>,
}

impl<'a> ProgramResume<'a> {
    /// Create a report for `argv` with no working directory.
    pub const fn new(argv: &'a [&'a str]) -> Self {
        Self { argv, cwd: None }
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.to_string())
}

fn validate_auth(pid: u32, time: u64, token: &str) -> io::Result<()> {
    if !(22..=64).contains(&token.len())
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(invalid(
            "program resume token must be 22-64 characters from [A-Za-z0-9_-]",
        ));
    }
    if pid == 0 || time == 0 {
        return Err(invalid("program resume pid and time must be nonzero"));
    }
    Ok(())
}

fn validate_report(report: &ProgramResume<'_>) -> io::Result<()> {
    let Some(program) = report.argv.first() else {
        return Err(invalid("program resume argv is empty"));
    };
    if report.argv.len() > MAX_ARGV {
        return Err(invalid("program resume argv exceeds 64 elements"));
    }
    // Base64 never shrinks its input, so text longer than the whole sequence
    // limit cannot fit. Reject it before scanning, encoding, and hashing.
    let raw_len = report
        .argv
        .iter()
        .chain(report.cwd.as_ref())
        .map(|s| s.len());
    if raw_len.fold(0usize, usize::saturating_add) > MAX_SEQUENCE_LEN {
        return Err(invalid("program resume sequence exceeds 2048 bytes"));
    }
    // A bare name is one normal component, so `.`, `..`, and Windows
    // drive-relative names such as `C:app` count as relative paths.
    let mut parts = Path::new(program).components();
    let bare = !program.contains(std::path::is_separator)
        && !program.starts_with('-')
        && matches!(
            (parts.next(), parts.next()),
            (Some(Component::Normal(_)), None)
        );
    if program.is_empty() || !(bare || Path::new(program).is_absolute()) {
        return Err(invalid(
            "program resume argv[0] must be an absolute path or a bare command name",
        ));
    }
    if report
        .argv
        .iter()
        .chain(report.cwd.as_ref())
        .any(|s| s.chars().any(char::is_control))
    {
        return Err(invalid("program resume text contains a control character"));
    }
    if report.cwd.is_some_and(|cwd| !Path::new(cwd).is_absolute()) {
        return Err(invalid("program resume cwd must be an absolute path"));
    }
    Ok(())
}

/// Append `:mac=<hex>` for `body` and frame the sequence.
fn finish(body: String, token: &str) -> io::Result<String> {
    let digest = Sha256::new()
        .chain_update(body.as_bytes())
        .chain_update(b":")
        .chain_update(token.as_bytes())
        .finalize();
    let mut sequence = String::with_capacity(body.len() + 82);
    sequence.push_str("\x1b]7577;");
    sequence.push_str(&body);
    sequence.push_str(":mac=");
    for byte in digest {
        write!(sequence, "{byte:02x}").unwrap();
    }
    sequence.push_str("\x1b\\");
    if sequence.len() > MAX_SEQUENCE_LEN {
        return Err(invalid("program resume sequence exceeds 2048 bytes"));
    }
    Ok(sequence)
}

/// Write one program resume report without flushing.
///
/// `pid` is the process that `report` brings back. It is usually
/// [`std::process::id`], but a wrapper can report for the process it
/// starts. `time` is the current time in seconds since the Unix epoch.
/// Terminals ignore a report whose time is far from their clock, so build
/// each report when it is sent. `token` is the value of [`TOKEN_ENV`].
///
/// All inputs are validated before any bytes are written. An invalid token,
/// a zero `pid` or `time`, an invalid command or directory, or a sequence
/// beyond [`MAX_SEQUENCE_LEN`] bytes or [`MAX_ARGV`] elements returns
/// [`io::ErrorKind::InvalidInput`]. When the command changes to one that
/// this function rejects, send [`write_program_resume_clear`] so that the
/// terminal does not resume the earlier command.
///
/// ```
/// use uncurses::ansi::program_resume::{ProgramResume, write_program_resume};
///
/// let report = ProgramResume::new(&["resume-wrap", "ssh", "devbox"]);
/// let mut bytes = Vec::new();
/// write_program_resume(&mut bytes, &report, 90412, 1795543200, "dummy-token-replace-me")
///     .unwrap();
/// assert_eq!(
///     bytes,
///     b"\x1b]7577;pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94\
///       :mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65\x1b\\",
/// );
/// ```
pub fn write_program_resume<W: Write>(
    w: &mut W,
    report: &ProgramResume<'_>,
    pid: u32,
    time: u64,
    token: &str,
) -> io::Result<()> {
    validate_auth(pid, time, token)?;
    validate_report(report)?;
    let mut body = format!("pid={pid}:time={time}:argv=");
    for (i, arg) in report.argv.iter().enumerate() {
        if i > 0 {
            body.push(',');
        }
        STANDARD.encode_string(arg, &mut body);
    }
    if let Some(cwd) = report.cwd {
        body.push_str(":cwd=");
        STANDARD.encode_string(cwd, &mut body);
    }
    w.write_all(finish(body, token)?.as_bytes())
}

/// Write one clear report for `pid` without flushing.
///
/// The terminal removes the record for `pid`. Send it when the user ends the
/// program, not when the program exits because the terminal closed.
/// `pid`, `time`, and `token` follow the rules of [`write_program_resume`].
pub fn write_program_resume_clear<W: Write>(
    w: &mut W,
    pid: u32,
    time: u64,
    token: &str,
) -> io::Result<()> {
    validate_auth(pid, time, token)?;
    w.write_all(finish(format!("pid={pid}:time={time}:clear=1"), token)?.as_bytes())
}

/// Append the bytes written by [`write_program_resume`] to `buf`.
///
/// Returns `InvalidInput` before appending when the report is invalid.
#[inline]
pub fn push_program_resume(
    buf: &mut Vec<u8>,
    report: &ProgramResume<'_>,
    pid: u32,
    time: u64,
    token: &str,
) -> io::Result<()> {
    write_program_resume(buf, report, pid, time, token)
}

/// Append the bytes written by [`write_program_resume_clear`] to `buf`.
///
/// Returns `InvalidInput` before appending when the authentication values are invalid.
#[inline]
pub fn push_program_resume_clear(
    buf: &mut Vec<u8>,
    pid: u32,
    time: u64,
    token: &str,
) -> io::Result<()> {
    write_program_resume_clear(buf, pid, time, token)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "dummy-token-replace-me";
    const PID: u32 = 74877;
    const TIME: u64 = 1795543200;

    fn report(report: &ProgramResume<'_>, pid: u32) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        write_program_resume(&mut bytes, report, pid, TIME, TOKEN).map(|()| bytes)
    }

    #[test]
    fn program_resume_matches_specification_examples() {
        let nvim = [
            "nvim",
            "-S",
            "/home/user/.local/state/nvim/sessions/8f2c1d.vim",
        ];
        assert_eq!(
            report(&ProgramResume::new(&nvim), PID).unwrap(),
            b"\x1b]7577;pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,\
              L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt\
              :mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b\x1b\\"
        );
        assert_eq!(
            report(
                &ProgramResume::new(&["resume-wrap", "ssh", "devbox"]),
                90412
            )
            .unwrap(),
            b"\x1b]7577;pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94\
              :mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65\x1b\\"
        );

        #[cfg(unix)]
        {
            let mut lazygit = ProgramResume::new(&["lazygit"]);
            lazygit.cwd = Some("/home/user/src/project");
            assert_eq!(
                report(&lazygit, PID).unwrap(),
                b"\x1b]7577;pid=74877:time=1795543200:argv=bGF6eWdpdA==\
                  :cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==\
                  :mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1\x1b\\"
            );
        }

        let mut clear = Vec::new();
        write_program_resume_clear(&mut clear, PID, TIME, TOKEN).unwrap();
        assert_eq!(
            clear,
            b"\x1b]7577;pid=74877:time=1795543200:clear=1\
              :mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\"
        );
    }

    #[test]
    fn push_resume_writers_match_and_preserve_invalid_output() {
        let report = ProgramResume::new(&["resume-wrap", "ssh"]);
        let mut pushed = b"prefix".to_vec();
        let mut written = pushed.clone();
        push_program_resume(&mut pushed, &report, PID, TIME, TOKEN).unwrap();
        write_program_resume(&mut written, &report, PID, TIME, TOKEN).unwrap();
        assert_eq!(pushed, written);

        pushed.clear();
        written.clear();
        push_program_resume_clear(&mut pushed, PID, TIME, TOKEN).unwrap();
        write_program_resume_clear(&mut written, PID, TIME, TOKEN).unwrap();
        assert_eq!(pushed, written);

        pushed = b"prefix".to_vec();
        assert!(
            push_program_resume(&mut pushed, &ProgramResume::new(&[]), PID, TIME, TOKEN).is_err()
        );
        assert_eq!(pushed, b"prefix");
        assert!(push_program_resume_clear(&mut pushed, 0, TIME, TOKEN).is_err());
        assert_eq!(pushed, b"prefix");
    }

    #[test]
    fn program_resume_accepts_empty_later_arguments() {
        let bytes = report(&ProgramResume::new(&["app", ""]), PID).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains(":argv=YXBw,:mac="), "{text:?}");
    }

    #[cfg(windows)]
    #[test]
    fn program_resume_accepts_windows_absolute_paths() {
        let mut resume = ProgramResume::new(&[r"C:\Program Files\App\app.exe"]);
        resume.cwd = Some(r"C:\work");
        assert!(report(&resume, PID).is_ok());
        resume.cwd = Some(r"\work");
        assert!(report(&resume, PID).is_err());
        assert!(report(&ProgramResume::new(&["C:app.exe"]), PID).is_err());
    }

    #[test]
    fn invalid_program_resume_writes_nothing() {
        let long = "x".repeat(MAX_SEQUENCE_LEN);
        let many = ["a"; MAX_ARGV + 1];
        for (argv, cwd) in [
            (&[][..], None),
            (&[""][..], None),
            (&["./run.sh"][..], None),
            (&["."][..], None),
            (&[".."][..], None),
            (&["bin/app"][..], None),
            (&["-x"][..], None),
            (&["app", "a\nb"][..], None),
            (&["app", "\u{85}"][..], None),
            (&["app"][..], Some("relative")),
            (&["app"][..], Some("/tmp/\x1b")),
            (&["app", long.as_str()][..], None),
            (&many[..], None),
        ] {
            let resume = ProgramResume { argv, cwd };
            let mut bytes = Vec::new();
            let err = write_program_resume(&mut bytes, &resume, PID, TIME, TOKEN).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{argv:?} {cwd:?}");
            assert!(bytes.is_empty(), "{argv:?} {cwd:?}");
        }

        let ok = ProgramResume::new(&["app"]);
        for (pid, time, token) in [
            (0, TIME, TOKEN),
            (PID, 0, TOKEN),
            (PID, TIME, "short"),
            (PID, TIME, "dummy:token:replace:me"),
            (PID, TIME, &"t".repeat(65)),
        ] {
            let mut bytes = Vec::new();
            let err = write_program_resume(&mut bytes, &ok, pid, time, token).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            let err = write_program_resume_clear(&mut bytes, pid, time, token).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            assert!(bytes.is_empty());
        }
    }

    #[test]
    fn program_resume_sequence_limit_counts_framing() {
        // The framing, keys, mac, and `app,` use 114 bytes with this pid and
        // time. 1449 bytes encode to 1932, so one more base64 group exceeds
        // the limit.
        let fits = "a".repeat(1449);
        let fits_bytes = report(&ProgramResume::new(&["app", &fits]), PID).unwrap();
        assert!(fits_bytes.len() <= MAX_SEQUENCE_LEN);
        let over = "a".repeat(fits.len() + 3);
        assert!(fits_bytes.len() + 4 > MAX_SEQUENCE_LEN);
        assert!(report(&ProgramResume::new(&["app", &over]), PID).is_err());
        assert!(report(&ProgramResume::new(&["a"; MAX_ARGV]), PID).is_ok());
    }
}
