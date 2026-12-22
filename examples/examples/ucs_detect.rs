//! Compare `WidthMode::Grapheme` with the ucs-detect probe strings.
//!
//! The probes come from <https://github.com/jquast/ucs-detect>, and their
//! expected widths come from wcwidth. Generate them, then pipe them in:
//!
//! ```text
//! python3 .github/scripts/ucs_detect_probes.py ../ucs-detect > probes.tsv
//! cargo run -p examples --example ucs_detect < probes.tsv
//! ```
//!
//! The example prints the pass rate for each probe category and the first
//! mismatches. It exits with status 1 when any probe does not match. Two kinds
//! of probes are counted apart and do not fail the run:
//!
//! * A probe with a code point that the ICU data does not assign yet, because
//!   ucs-detect can use a newer Unicode version than ICU.
//! * A probe of more than one grapheme cluster. uncurses measures each cluster
//!   alone, but wcwidth can measure a conjunct across a cluster boundary.

use std::collections::BTreeMap;
use std::io::{self, BufRead};
use std::process::ExitCode;

use icu_properties::CodePointMapData;
use icu_properties::props::GeneralCategory;
use uncurses::text::{WidthMode, grapheme_cells};

#[derive(Default)]
struct Stats {
    total: u32,
    pass: u32,
    unassigned: u32,
    cross_cluster: u32,
    misses: Vec<String>,
}

fn main() -> io::Result<ExitCode> {
    let gc = CodePointMapData::<GeneralCategory>::new();
    let mut stats: BTreeMap<String, Stats> = BTreeMap::new();
    for line in io::stdin().lock().lines() {
        let line = line?;
        let mut fields = line.split('\t');
        let (Some(category), Some(hex), Some(want)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let text: String = hex
            .split(' ')
            .filter_map(|h| u32::from_str_radix(h, 16).ok().and_then(char::from_u32))
            .collect();
        let want: u32 = want.parse().unwrap_or(0);
        let (clusters, got) = grapheme_cells(&text, WidthMode::Grapheme, false)
            .fold((0, 0), |(n, sum), (_, w)| (n + 1, sum + u32::from(w)));
        let entry = stats.entry(category.to_owned()).or_default();
        entry.total += 1;
        if got == want {
            entry.pass += 1;
        } else if text
            .chars()
            .any(|c| gc.get(c) == GeneralCategory::Unassigned)
        {
            entry.unassigned += 1;
        } else if clusters > 1 {
            entry.cross_cluster += 1;
        } else {
            entry.misses.push(format!("{hex} want {want} got {got}"));
        }
    }

    let mut failed = false;
    for (category, s) in &stats {
        let rate = f64::from(s.pass) * 100.0 / f64::from(s.total);
        println!(
            "{category:10} {:>7}/{:<7} {rate:6.2}%  unassigned {}  cross-cluster {}  fail {}",
            s.pass,
            s.total,
            s.unassigned,
            s.cross_cluster,
            s.misses.len()
        );
        for miss in s.misses.iter().take(5) {
            println!("    {miss}");
        }
        failed |= !s.misses.is_empty();
    }
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}
