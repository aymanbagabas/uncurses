//! Report how the terminal can resume this program with OSC 7577.
//!
//! Run with `cargo run -p examples --example program_resume`. Press `space`
//! or `enter` to increment a counter. Each change reports a new resume
//! command that carries the count, so a supporting terminal that restarts
//! brings the program back at the same count. `q`, `Esc`, or `Ctrl-C` ends
//! the program and clears the record. On Unix, `Ctrl-Z` suspends the
//! program, and it reports again when it continues.
//!
//! The terminal must set `OSC7577_TOKEN`. Without it, the example runs and
//! sends no reports. Add `-- --preview` to print an escaped report built
//! with a placeholder token, without a terminal session.

use std::io;

use uncurses::ansi::program_resume::{ProgramResume, write_program_resume};
use uncurses::buffer::SurfaceMut;
use uncurses::event::{Event, Key};
use uncurses::program::Program;
use uncurses::style::Style;
use uncurses::terminal::{Stdin, Stdout};
use uncurses::text::TextSurface;

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut count = 0u32;
    let mut preview = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--count" => count = args.next().and_then(|n| n.parse().ok()).unwrap_or(0),
            "--preview" => preview = true,
            _ => {}
        }
    }
    let exe = std::env::current_exe()?;
    let exe = exe.to_str().ok_or(io::ErrorKind::InvalidData)?;
    let cwd = std::env::current_dir()?;
    let cwd = cwd.to_str().ok_or(io::ErrorKind::InvalidData)?;

    if preview {
        let count = count.to_string();
        let argv = [exe, "--count", &count];
        let mut report = ProgramResume::new(&argv);
        report.cwd = Some(cwd);
        let mut bytes = Vec::new();
        write_program_resume(
            &mut bytes,
            &report,
            std::process::id(),
            1795543200,
            "dummy-token-replace-me",
        )?;
        println!("{}", bytes.escape_ascii());
        return Ok(());
    }

    let mut program = Program::stdio()?;
    let result = (|| {
        program.init()?;
        program.enter_alt_screen()?;
        program.hide_cursor()?;
        run(&mut program, exe, cwd, count)
    })();
    let finish = program.finish();
    result.and(finish)
}

fn run(
    program: &mut Program<Stdin, Stdout>,
    exe: &str,
    cwd: &str,
    mut count: u32,
) -> io::Result<()> {
    let quit: [Key; 3] = ["q", "esc", "ctrl+c"].map(|s| s.parse().unwrap());
    let step: [Key; 2] = ["enter", "space"].map(|s| s.parse().unwrap());
    #[cfg(unix)]
    let suspend: Key = "ctrl+z".parse().unwrap();

    report(program, exe, cwd, count)?;
    loop {
        match program.read_event()? {
            Event::KeyPress(key) if quit.contains(&key) => {
                // The user ended the program, so the terminal should not
                // bring it back. Errors and lost terminals skip this.
                return program.clear_program_resume();
            }
            Event::KeyPress(key) if step.contains(&key) => {
                count = count.saturating_add(1);
                report(program, exe, cwd, count)?;
            }
            #[cfg(unix)]
            Event::KeyPress(key) if !key.is_repeat() && key == suspend => {
                program.suspend()?;
                program.resume()?;
                // Another program may have replaced the record while this
                // one was stopped.
                report(program, exe, cwd, count)?;
            }
            Event::Resize(_) => {
                program.autoresize()?;
                draw(program, exe, count)?;
            }
            _ => {}
        }
    }
}

fn report(
    program: &mut Program<Stdin, Stdout>,
    exe: &str,
    cwd: &str,
    count: u32,
) -> io::Result<()> {
    let count_arg = count.to_string();
    let argv = [exe, "--count", &count_arg];
    let mut resume = ProgramResume::new(&argv);
    resume.cwd = Some(cwd);
    program.set_program_resume(&resume)?;
    draw(program, exe, count)
}

fn draw(program: &mut Program<Stdin, Stdout>, exe: &str, count: u32) -> io::Result<()> {
    let supported = program.supports_program_resume();
    let screen = program.screen_mut();
    screen.clear();
    let dim = Style::new().faint();
    screen.set_str((2, 1), &format!("Count: {count}"), Style::new().bold());
    let status = if supported {
        format!("Reported: {exe} --count {count}")
    } else {
        String::from("OSC7577_TOKEN is not set, so no report was sent.")
    };
    screen.set_str((2, 3), &status, Style::new());
    let quit = "space/enter: increment   q: quit and clear the record";
    screen.set_str((2, 5), quit, dim);
    #[cfg(unix)]
    screen.set_str((2, 6), "ctrl+z: suspend, then report again on resume", dim);
    screen.render()
}
