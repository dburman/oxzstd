//! Speed on web responses, compressed the way a proxy does it: one [`StreamCompressor`] reused
//! for every response, no checksum, 1 MiB frames, the body written as it arrives in 16 KiB
//! pieces and flushed every 256 KiB. Each response is different, so what setting up costs,
//! and how well the processor predicts data it hasn't seen, both count as they do for real.
//!
//! `cargo bench --bench web_responses -- [--level=N] [--rounds=N] [--no-length] [--tsv]
//! [DIR...]`: level 1 by default. With directories, the HTML, CSS, JavaScript, JSON and SVG
//! files in them are the responses; otherwise made-up ones are. `--no-length` leaves out the
//! size hint, as for a response without a `Content-Length`. Each size is timed over `N`
//! rounds (default 7), taking turns, and the fastest counts. `--tsv` is for
//! `scripts/compare-builds.sh`, which compares two versions.

#![allow(
    clippy::unwrap_used,
    clippy::print_stdout,
    clippy::cast_precision_loss,
    reason = "a benchmark: its output is its report, and a panic is a broken benchmark"
)]

#[path = "../tests/common/mod.rs"]
mod common;

use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use common::Rng;
use oxzstd::{Options, StreamCompressor};

/// The size classes: name, and the sizes from and up to (not including).
const CLASSES: [(&str, usize, usize); 5] = [
    ("1-4k", 1 << 10, 4 << 10),
    ("4-16k", 4 << 10, 16 << 10),
    ("16-64k", 16 << 10, 64 << 10),
    ("64-256k", 64 << 10, 256 << 10),
    ("256k-2m", 256 << 10, 2 << 20),
];

/// The most responses, and about the most bytes, in a class.
const MOST: usize = 800;
const MOST_BYTES: usize = 6 << 20;

/// An API response: an array of records.
fn json(len: usize, seed: u64) -> Vec<u8> {
    let mut rng = Rng::new(seed);
    let mut out = String::from("{\"items\":[");
    while out.len() < len {
        let name = common::text(8 + rng.below(40) as usize, rng.next());
        let name = String::from_utf8_lossy(&name).replace('\n', " ");
        let _ = write!(
            out,
            "{{\"id\":{},\"name\":\"{name}\",\"active\":{},\"score\":{}.{},\"tags\":[\"t{}\"]}},",
            rng.below(1_000_000),
            rng.below(2) == 0,
            rng.below(100),
            rng.below(100),
            rng.below(50),
        );
    }
    out.truncate(len);
    out.into_bytes()
}

/// A style sheet.
fn css(len: usize, seed: u64) -> Vec<u8> {
    const PROPERTIES: [&str; 8] = [
        "margin",
        "padding",
        "width",
        "height",
        "top",
        "left",
        "font-size",
        "line-height",
    ];
    let mut rng = Rng::new(seed);
    let mut out = String::new();
    while out.len() < len {
        let class = common::text(4 + rng.below(12) as usize, rng.next());
        let class = String::from_utf8_lossy(&class).replace([' ', '\n'], "-");
        let _ = writeln!(out, ".{class} {{");
        for _ in 0..=rng.below(5) {
            let property = PROPERTIES[rng.below(8) as usize];
            let _ = writeln!(out, "  {property}: {}px;", rng.below(64));
        }
        let _ = writeln!(out, "  color: #{:06x};\n}}", rng.below(1 << 24));
    }
    out.truncate(len);
    out.into_bytes()
}

/// Made-up responses, every size in a class as likely.
fn made_up() -> Vec<Vec<u8>> {
    let mut rng = Rng::new(71);
    let mut out = Vec::new();
    for (_, from, to) in CLASSES {
        let mut bytes = 0;
        for i in 0..MOST {
            let len = from + rng.below((to - from) as u64) as usize;
            let seed = rng.next();
            out.push(match i % 3 {
                0 => common::html(len, seed),
                1 => json(len, seed),
                _ => css(len, seed),
            });
            bytes += len;
            if bytes >= MOST_BYTES {
                break;
            }
        }
    }
    out
}

/// Adds the web files under `dir` to `out`.
fn read_files(dir: &Path, out: &mut Vec<Vec<u8>>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<_> = entries.flatten().collect();
    // The same order every time.
    paths.sort_by_key(std::fs::DirEntry::path);
    for e in paths {
        let path = e.path();
        // Not through links, which can lead round in circles.
        let Ok(kind) = e.file_type() else { continue };
        let web = path.extension().is_some_and(|x| {
            ["html", "css", "js", "json", "svg"]
                .iter()
                .any(|w| x.eq_ignore_ascii_case(w))
        });
        if kind.is_dir() {
            read_files(&path, out);
        } else if kind.is_file() && web && e.metadata().is_ok_and(|m| m.len() < 2 << 20) {
            out.extend(std::fs::read(&path));
        }
    }
}

/// Picks up to [`MOST`] of `all` for each class, in a shuffled order.
fn classes(mut all: Vec<Vec<u8>>) -> Vec<(&'static str, Vec<Vec<u8>>)> {
    let mut rng = Rng::new(72);
    for i in (1..all.len()).rev() {
        all.swap(i, rng.below(i as u64 + 1) as usize);
    }
    let mut out: Vec<(&str, Vec<Vec<u8>>)> = Vec::new();
    for (name, from, to) in CLASSES {
        let mut bytes = 0;
        let picked: Vec<Vec<u8>> = all
            .iter()
            .filter(|r| (from..to).contains(&r.len()))
            .take(MOST)
            .take_while(|r| {
                bytes += r.len();
                bytes <= MOST_BYTES + r.len()
            })
            .cloned()
            .collect();
        if !picked.is_empty() {
            out.push((name, picked));
        }
    }
    // A bit of everything, mostly small, as a site's responses are.
    let mut mixed: Vec<Vec<u8>> = out
        .iter()
        .zip([300, 300, 150, 40, 8])
        .flat_map(|((_, r), n)| r.iter().take(n).cloned())
        .collect();
    for i in (1..mixed.len()).rev() {
        mixed.swap(i, rng.below(i as u64 + 1) as usize);
    }
    out.push(("mixed", mixed));
    out
}

/// Compresses `body` as a proxy would, giving each piece of output to `sent`.
fn respond(c: &mut StreamCompressor, body: &[u8], length: bool, mut sent: impl FnMut(&[u8])) {
    c.set_size_hint(length.then_some(body.len() as u64));
    let mut out = Vec::with_capacity(body.len().min(16 << 10) + 1024);
    let mut unflushed = 0;
    for piece in body.chunks(16 << 10) {
        c.write(piece, &mut out);
        unflushed += piece.len();
        if unflushed >= 256 << 10 {
            unflushed = 0;
            c.flush(&mut out);
        }
        if out.len() >= 16 << 10 {
            sent(&out);
            out.clear();
        }
    }
    c.finish(&mut out);
    sent(&out);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |name: &str| args.iter().find_map(|a| a.strip_prefix(name));
    let level: i32 = value("--level=").map_or(1, |v| v.parse().unwrap());
    let rounds: usize = value("--rounds=").map_or(7, |v| v.parse().unwrap()).max(1);
    let length = !args.iter().any(|a| a == "--no-length");
    let tsv = args.iter().any(|a| a == "--tsv");

    let mut all = Vec::new();
    for dir in args.iter().filter(|a| !a.starts_with("--")) {
        read_files(Path::new(dir), &mut all);
    }
    let classes = classes(if all.is_empty() { made_up() } else { all });

    let mut c = StreamCompressor::new(Options::new(level).checksum(false), None);
    c.set_frame_size(1 << 20);
    // The output's size and a hash of it (FNV-1a), which also checks that it decodes.
    let sizes: Vec<(usize, u64)> = classes
        .iter()
        .map(|(name, responses)| {
            let (mut size, mut hash) = (0, 0xcbf2_9ce4_8422_2325_u64);
            for body in responses {
                let mut whole = Vec::new();
                respond(&mut c, body, length, |out| whole.extend_from_slice(out));
                let decoded = oxzstd::decompress(&whole).unwrap();
                assert!(decoded == *body, "a {name} response doesn't decode");
                size += whole.len();
                for &b in &whole {
                    hash = (hash ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
                }
            }
            (size, hash)
        })
        .collect();
    let mut best = vec![Duration::MAX; classes.len()];
    for _ in 0..rounds {
        for ((_, responses), best) in classes.iter().zip(&mut best) {
            let start = Instant::now();
            for body in responses {
                respond(&mut c, body, length, |out| {
                    std::hint::black_box(out);
                });
            }
            *best = start.elapsed().min(*best);
        }
    }

    if !tsv {
        println!(
            "level {level}, {} the length known\n{:<9} {:>9} {:>10} {:>7} {:>8} {:>12}",
            if length { "with" } else { "without" },
            "size",
            "responses",
            "bytes",
            "ratio",
            "MB/s",
            "us/response",
        );
    }
    for (((name, responses), (size, hash)), best) in classes.iter().zip(&sizes).zip(&best) {
        let bytes: usize = responses.iter().map(Vec::len).sum();
        let seconds = best.as_secs_f64();
        if tsv {
            println!("{name}\t{}\t{size}\t{hash:016x}", best.as_nanos());
        } else {
            println!(
                "{name:<9} {:>9} {bytes:>10} {:>7.2} {:>8.1} {:>12.1}",
                responses.len(),
                bytes as f64 / *size as f64,
                bytes as f64 / 1e6 / seconds,
                seconds * 1e6 / responses.len() as f64,
            );
        }
    }
}
