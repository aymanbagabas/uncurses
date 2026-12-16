//! Decoder micro-benchmarks (nightly only).
//!
//! The decoder runs on every byte a terminal sends, so a keystroke, a mouse
//! move and a paste all land here. These time the shapes that actually
//! arrive rather than a synthetic worst case. Build and run them with:
//!
//! ```sh
//! RUSTFLAGS="--cfg uncurses_bench" cargo +nightly bench
//! ```
//!
//! Nothing compiles this module unless `--cfg uncurses_bench` is set, so it
//! has no effect on normal builds, tests, or downstream consumers.

extern crate test;

use test::{Bencher, black_box};

use super::util::scan_string;
use super::{Decoder, DecoderFlags};

fn decoder() -> Decoder {
    Decoder::new(DecoderFlags::empty())
}

/// Drive `input` through the decoder to exhaustion, once per iteration.
///
/// This walks [`Decoder::parse_one_run`], the entry point an `EventSource`
/// calls, rather than collecting into a `Vec`: the allocation would be the
/// larger cost on a stream of short sequences and would bury what the parser
/// itself does.
fn bench_parse(b: &mut Bencher, input: &[u8]) {
    let mut d = decoder();
    b.iter(|| {
        let mut rest = black_box(input);
        let mut events = 0usize;
        loop {
            let (consumed, event) = d.parse_one_run(rest);
            if consumed == 0 && event.is_none() {
                break;
            }
            black_box(&event);
            rest = &rest[consumed..];
            events += usize::from(event.is_some());
        }
        events
    });
}

#[bench]
fn csi_cursor_up(b: &mut Bencher) {
    // The smallest CSI worth parsing: no parameters, no intermediates.
    bench_parse(b, b"\x1b[A");
}

#[bench]
fn csi_sgr_truecolor(b: &mut Bencher) {
    // Parameter-heavy, with the colon subparameters SGR allows.
    bench_parse(b, b"\x1b[38:2::255:100:50m");
}

#[bench]
fn csi_sgr_semicolons(b: &mut Bencher) {
    bench_parse(b, b"\x1b[0;1;38;5;214;48;5;236m");
}

#[bench]
fn csi_private_mode(b: &mut Bencher) {
    // A private prefix, which the parameter scan has to step over.
    bench_parse(b, b"\x1b[?2048h");
}

#[bench]
fn csi_intermediate(b: &mut Bencher) {
    // An intermediate byte, the region a control sequence may or may not
    // have: DECSCUSR.
    bench_parse(b, b"\x1b[2 q");
}

#[bench]
fn csi_sgr_mouse(b: &mut Bencher) {
    // Emitted per mouse move, so the hottest sequence in a drag.
    bench_parse(b, b"\x1b[<0;10;20M");
}

#[bench]
fn csi_unrecognized(b: &mut Bencher) {
    // Falls through every recogniser, so it pays the whole chain.
    bench_parse(b, b"\x1b[99;99;99~");
}

#[bench]
fn dcs_decrpss_cursor_style(b: &mut Bencher) {
    // A DCS reads a control sequence twice: the command section, then the
    // setting it reports.
    bench_parse(b, b"\x1bP1$r2 q\x1b\\");
}

#[bench]
fn dcs_xtgettcap(b: &mut Bencher) {
    bench_parse(b, b"\x1bP1+r6B663133=1B5B313B3250\x1b\\");
}

#[bench]
fn dcs_xtgettcap_c1_batch_64(b: &mut Bencher) {
    bench_parse(b, &b"\x901+r544E=787465726D\x9c".repeat(64));
}

#[bench]
fn dcs_xtgettcap_c1_batch_256(b: &mut Bencher) {
    bench_parse(b, &b"\x901+r544E=787465726D\x9c".repeat(256));
}

#[bench]
fn mixed_stream(b: &mut Bencher) {
    // What an application actually reads in a busy moment: text with
    // styling and a mouse report threaded through it.
    let mut input = Vec::new();
    for i in 0..64 {
        input.extend_from_slice(b"\x1b[0;1;32mhello \x1b[m");
        input.extend_from_slice(b"\x1b[<35;12;7M");
        input.extend_from_slice(format!("row {i}\r\n").as_bytes());
    }
    bench_parse(b, &input);
}

#[bench]
fn plain_text(b: &mut Bencher) {
    // The baseline: no escape sequences at all, so anything the parser
    // costs shows up as the difference from this.
    bench_parse(b, b"the quick brown fox jumps over the lazy dog");
}

fn bench_string_scan(b: &mut Bencher, data: &[u8], allow_bel: bool) {
    b.iter(|| black_box(scan_string(black_box(data), allow_bel)));
}

#[bench]
fn string_scan_short_ascii(b: &mut Bencher) {
    bench_string_scan(b, b"short string with no controls", true);
}

#[bench]
fn string_scan_ascii_1k(b: &mut Bencher) {
    let data = [vec![b'a'; 1024], b"\x1b\\".to_vec()].concat();
    bench_string_scan(b, &data, false);
}

#[bench]
fn string_scan_ascii_8k(b: &mut Bencher) {
    let data = [vec![b'a'; 8192], b"\x1b\\".to_vec()].concat();
    bench_string_scan(b, &data, false);
}

#[bench]
fn string_scan_malformed_utf8_8k(b: &mut Bencher) {
    let data = [vec![0xff; 8192], b"\x1b\\".to_vec()].concat();
    bench_string_scan(b, &data, false);
}

#[bench]
fn string_scan_osc_1k(b: &mut Bencher) {
    let data = [vec![b'a'; 1024], b"\x07".to_vec()].concat();
    bench_string_scan(b, &data, true);
}

#[bench]
fn string_scan_utf8_1k(b: &mut Bencher) {
    let data = ["✅".as_bytes().repeat(256), b"\x1b\\".to_vec()].concat();
    bench_string_scan(b, &data, false);
}

fn bench_paste(b: &mut Bencher, payload: &[u8]) {
    let input = [payload, b"\x1b[201~"].concat();
    let mut decoder = decoder();
    b.iter(|| {
        let (start_consumed, start) = decoder.parse_one_run(b"\x1b[200~");
        black_box((start_consumed, start));
        let (body_consumed, body) = decoder.parse_one_run(black_box(&input));
        black_box((body_consumed, body));
        let (end_consumed, end) = decoder.parse_one_run(&[]);
        black_box((end_consumed, end));
    });
}

#[bench]
fn paste_scan_short(b: &mut Bencher) {
    bench_paste(b, b"short paste payload");
}

#[bench]
fn paste_scan_ascii_1k(b: &mut Bencher) {
    bench_paste(b, &vec![b'a'; 1024]);
}

#[bench]
fn paste_scan_ascii_8k(b: &mut Bencher) {
    bench_paste(b, &vec![b'a'; 8192]);
}

#[bench]
fn paste_scan_escapes_1k(b: &mut Bencher) {
    bench_paste(b, &b"\x1b[A".repeat(342));
}
