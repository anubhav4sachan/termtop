//! Random and damaged input for every parser of outside data: whatever arrives, no panic.
//! Seeded, so a failure repeats. Not coverage-guided (that would take cargo-fuzz and nightly).
//! `FUZZ_ROUNDS=200000 cargo test --release fuzz` runs it long.

use crate::input::{parse_keys, KeyState};

/// xorshift64: enough to scramble bytes, and no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// Bytes that tend to sit on a parser's edges.
const EDGES: [&[u8]; 14] = [
    b"\xff\xff",
    b"\xff\xff\xff\xff",
    b"\0\0\0\0",
    b"\x10\0\0\0",
    b"\"",
    b"\\",
    b"\\ud800",
    b"{",
    b":",
    b"\x1b[",
    b")",
    b"\n",
    "\u{1F600}".as_bytes(),
    b"99999999999999999999",
];

/// `seed` with a few cuts, flips, insertions and repeats; now and then plain noise.
fn damage(rng: &mut Rng, seed: &[u8]) -> Vec<u8> {
    let mut v = if rng.below(16) == 0 {
        (0..rng.below(64)).map(|_| rng.next() as u8).collect()
    } else {
        // a window keeps each round cheap on the large captures
        let start = if rng.below(2) == 0 {
            0
        } else {
            rng.below(seed.len())
        };
        seed[start..]
            .iter()
            .take(2048)
            .copied()
            .collect::<Vec<u8>>()
    };
    for _ in 0..=rng.below(8) {
        let at = rng.below(v.len() + 1);
        match rng.below(5) {
            0 => v.truncate(at),
            1 if at < v.len() => v[at] = rng.next() as u8,
            2 => {
                let edge = EDGES[rng.below(EDGES.len())];
                v.splice(at..at, edge.iter().copied());
            }
            3 if at < v.len() => {
                let end = (at + rng.below(32)).min(v.len());
                let copy = v[at..end].to_vec();
                v.splice(at..at, copy);
            }
            _ if at < v.len() => {
                v.remove(at);
            }
            _ => v.push(rng.next() as u8),
        }
    }
    v
}

/// Feeds `parse` damaged copies of `seed`, printing the input that made it panic.
fn hammer(seed: &[u8], mut parse: impl FnMut(&[u8])) {
    let rounds = std::env::var("FUZZ_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000u32);
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for round in 0..rounds {
        let input = damage(&mut rng, seed);
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parse(&input)));
        assert!(ok.is_ok(), "round {round}: panic on {input:?}");
    }
}

fn text(b: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(b)
}

#[test]
fn netlink_replies() {
    use crate::net::netlink::{link_names, parse_addrs, parse_links, scan_datagram};
    let links = include_bytes!("../tests/fixtures/rtm_getlink.bin");
    let addrs = include_bytes!("../tests/fixtures/rtm_getaddr.bin");
    // the captures are [u32 length][datagram]...: skip the first length
    hammer(&links[4..], |b| {
        let found = parse_links(b);
        link_names(&found);
        scan_datagram(b);
    });
    hammer(&addrs[4..], |b| {
        parse_addrs(b, &Default::default());
    });
}

#[test]
fn gpu_properties() {
    hammer(include_bytes!("../tests/fixtures/gpuprops.bin"), |b| {
        crate::gpu::props::parse_props(b);
    });
}

#[test]
fn command_output() {
    use crate::net::wifi::{parse_ip_addr, parse_wifi};
    hammer(include_bytes!("../tests/fixtures/battery.json"), |b| {
        crate::json::scan_flat(&text(b));
        crate::sample::battery::parse_battery(&text(b));
    });
    hammer(
        include_bytes!("../tests/fixtures/wifi_with_ssid.json"),
        |b| {
            parse_wifi(&text(b));
        },
    );
    hammer(include_bytes!("../tests/fixtures/ip_addr.txt"), |b| {
        parse_ip_addr(&text(b));
    });
}

#[test]
fn proc_and_sys_files() {
    hammer(include_bytes!("../tests/fixtures/meminfo"), |b| {
        crate::sample::mem::parse_meminfo(&text(b));
    });
    hammer(
        b"5320 (com.termux) S 1 1 0 0 -1 0 0 0 0 0 5 0 0 0 20 0 1 0 9 1000000 250 0\n",
        |b| {
            crate::sample::proc::parse_stat(&text(b));
        },
    );
    hammer(b"300000 12\n2000000 7\n", |b| {
        crate::sample::cpu::parse_time_in_state(&text(b));
    });
}

#[test]
fn keys_and_options() {
    let mut state = KeyState::default();
    hammer(b"q\x1b[A\x1b[1;5B\x1bOA/abc\r\x7f", |b| {
        // the state carries over, as it does between two reads
        parse_keys(b, &mut state);
        if b.len() % 3 == 0 {
            parse_keys(&[], &mut state);
        }
    });
    hammer(b"sshd:8022,ntfy:8095", |b| {
        let _ = crate::net::probes::parse_svcs(&text(b));
        let _ = crate::net::probes::parse_ping(&text(b));
        let _ = crate::cli::parse_duration(&text(b));
    });
}

#[test]
fn text_on_its_way_to_the_screen() {
    use crate::view::text::{clean, trunc, visible_width};
    hammer(
        "\x1b[31mred\x1b[0m \u{6f22}\u{1F600}e\u{301}".as_bytes(),
        |b| {
            let cleaned = clean(&text(b));
            assert!(!cleaned.chars().any(char::is_control), "{cleaned:?}");
            for width in [0, 1, 7, 40] {
                assert!(visible_width(&trunc(&cleaned, width)) <= width);
            }
        },
    );
}
