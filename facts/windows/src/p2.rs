//! Probe 2: a pseudoconsole on named pipes, handed over while output flows.
//!
//! The host makes the pipes (our ends overlapped server ends, the
//! pseudoconsole's ends synchronous client ends). Client A reads; a counter
//! program prints numbered lines for 5 s; half way the host duplicates the
//! same ends into client B, A stops (its pending read is cancelled) and B
//! goes on. The numbers read by A and B together show whether a line was
//! lost or doubled. Then the host resizes the pseudoconsole and B asks
//! `mode con` for the size.

use std::time::Duration;

use crate::p1::{attach_client, echo_works, start_host, temp_file};
use crate::util::{fact, field, hex, note};

/// The numbers of `L<n>E` lines in the order they appear.
fn numbers(bytes: &[u8]) -> Vec<u64> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'L' {
            let mut j = i + 1;
            let mut n: u64 = 0;
            while j < bytes.len() && bytes[j].is_ascii_digit() && j - i < 12 {
                n = n * 10 + u64::from(bytes[j] - b'0');
                j += 1;
            }
            if j > i + 1 && j < bytes.len() && bytes[j] == b'E' {
                out.push(n);
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Steps in a list that are not +1: (gaps, repeats or steps back).
fn steps(list: &[u64]) -> (Vec<(u64, u64)>, Vec<(u64, u64)>) {
    let mut gaps = Vec::new();
    let mut back = Vec::new();
    for w in list.windows(2) {
        if w[1] > w[0] + 1 {
            gaps.push((w[0], w[1]));
        } else if w[1] <= w[0] {
            back.push((w[0], w[1]));
        }
    }
    (gaps, back)
}

pub fn run() {
    crate::util::watchdog(200);
    let prefix = "p2";
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut pane = match start_host(prefix, "named", &["cmd.exe", "/d", "/q"]) {
        Ok(p) => {
            fact(
                "p2.create_pseudoconsole_accepts_named_pipe_client_ends",
                "yes",
            );
            p
        }
        Err(e) => {
            fact(
                "p2.create_pseudoconsole_accepts_named_pipe_client_ends",
                format!("no ({e})"),
            );
            return;
        }
    };
    let Ok(mut a) = attach_client(prefix, &mut pane, "named", "a") else {
        return;
    };
    fact("p2.echo_on_named_pipes", echo_works(&mut a, "gh", "ij"));

    // Client B exists before the hand-over and holds no handles yet.
    let b_file = temp_file("b");
    let Ok(mut b) = crate::util::Peer::spawn("b", &["client", "ovl", &b_file]) else {
        fact("p2.handover", "no answer (client B did not start)");
        return;
    };

    let typed = format!("\"{exe}\" count 5000\r");
    a.call(&format!("write {}", hex(typed.as_bytes())), 5000);
    std::thread::sleep(Duration::from_millis(2500));

    let answer = pane
        .host
        .call(&format!("dup {}", b.pid()), 5000)
        .unwrap_or_default();
    let (Some(o), Some(i)) = (field(&answer, "out"), field(&answer, "in")) else {
        fact(
            "p2.handover.host_duplicated_ends_into_b",
            format!("no ({answer})"),
        );
        return;
    };
    fact("p2.handover.host_duplicated_ends_into_b", "yes");
    b.call(&format!("handles {o} {i}"), 5000);
    let stopped = a.call("stop", 10_000).unwrap_or_else(|| "no answer".into());
    b.call("start", 5000);
    note(format!("p2: A answered `{stopped}`"));
    fact(
        "p2.cancelled_read_result",
        field(&stopped, "cancel").unwrap_or("no answer"),
    );

    let done = b
        .call(&format!("wait {} 1 20000", hex(b"COUNT-DONE")), 22_000)
        .unwrap_or_default();
    fact(
        "p2.handover.counter_finished_seen_by_b",
        if done.starts_with("OK found") {
            "yes"
        } else {
            "no"
        },
    );

    let a_bytes = std::fs::read(temp_file("a")).unwrap_or_default();
    let b_bytes = std::fs::read(&b_file).unwrap_or_default();
    let na = numbers(&a_bytes);
    let nb = numbers(&b_bytes);
    let (ga, ba) = steps(&na);
    let (gb, bb) = steps(&nb);
    let mut all = na.clone();
    all.extend_from_slice(&nb);
    let max = all.iter().copied().max().unwrap_or(0);
    let mut seen = vec![0u32; max as usize + 1];
    for &n in &all {
        seen[n as usize] += 1;
    }
    let missing: Vec<u64> = (1..=max).filter(|&n| seen[n as usize] == 0).collect();
    let doubled: Vec<u64> = (1..=max).filter(|&n| seen[n as usize] > 1).collect();
    fact(
        "p2.handover.lines_read_by_a",
        format!(
            "{} (first {:?}, last {:?})",
            na.len(),
            na.first(),
            na.last()
        ),
    );
    fact(
        "p2.handover.lines_read_by_b",
        format!(
            "{} (first {:?}, last {:?})",
            nb.len(),
            nb.first(),
            nb.last()
        ),
    );
    fact(
        "p2.handover.gaps_inside_a",
        format!("{} {:?}", ga.len(), &ga[..ga.len().min(10)]),
    );
    fact(
        "p2.handover.gaps_inside_b",
        format!("{} {:?}", gb.len(), &gb[..gb.len().min(10)]),
    );
    fact(
        "p2.handover.steps_back_inside_a_or_b",
        format!(
            "{} {:?}",
            ba.len() + bb.len(),
            [&ba[..ba.len().min(5)], &bb[..bb.len().min(5)]].concat()
        ),
    );
    let boundary = match (na.last(), nb.first()) {
        (Some(&l), Some(&f)) if f == l + 1 => "exact: B's first line follows A's last".to_string(),
        (Some(&l), Some(&f)) if f > l + 1 => format!("gap: A ended at {l}, B began at {f}"),
        (Some(&l), Some(&f)) => format!("overlap: A ended at {l}, B began at {f}"),
        _ => "no answer (one side read no numbered line)".into(),
    };
    fact("p2.handover.boundary", boundary);
    fact(
        "p2.handover.numbers_missing_overall",
        format!(
            "{} of {max} {:?}",
            missing.len(),
            &missing[..missing.len().min(10)]
        ),
    );
    fact(
        "p2.handover.numbers_doubled_overall",
        format!("{} {:?}", doubled.len(), &doubled[..doubled.len().min(10)]),
    );
    let cut = na.last().copied().unwrap_or(0);
    let lost_at_cut = missing
        .iter()
        .filter(|&&n| n > cut.saturating_sub(5) && n <= cut + 5)
        .count();
    fact(
        "p2.handover.no_line_lost_or_doubled_at_handover",
        if lost_at_cut == 0 && doubled.is_empty() && !na.is_empty() && !nb.is_empty() {
            "yes"
        } else {
            "no"
        },
    );

    // Resize by the host after the hand-over; B asks the console.
    let r = pane.host.call("resize 100 40", 5000).unwrap_or_default();
    fact("p2.resize_by_host_after_handover.call", &r);
    std::thread::sleep(Duration::from_millis(500));
    let before = b
        .call("total", 5000)
        .and_then(|t| field(&t, "total").and_then(|v| v.parse::<usize>().ok()))
        .unwrap_or(0);
    b.call(
        &format!("write {}", hex(b"mode con & echo MODE^-DONE\r")),
        5000,
    );
    let m = b
        .call(&format!("wait {} 1 10000", hex(b"MODE-DONE")), 12_000)
        .unwrap_or_default();
    let b_bytes = std::fs::read(&b_file).unwrap_or_default();
    let tail = &b_bytes[before.min(b_bytes.len())..];
    let text = String::from_utf8_lossy(tail);
    let value = |key: &str| -> Option<String> {
        let at = text.find(key)?;
        let rest = &text[at + key.len()..];
        let digits: String = rest
            .chars()
            .skip_while(|c| !c.is_ascii_digit())
            .take_while(char::is_ascii_digit)
            .collect();
        Some(digits)
    };
    let (cols, lines) = (value("Columns:"), value("Lines:"));
    fact(
        "p2.resize_by_host_after_handover.mode_con",
        format!("columns {cols:?}, lines {lines:?} (asked for 100 x 40; wait {m})"),
    );
    fact(
        "p2.resize_by_host_after_handover.reaches_child",
        match (cols.as_deref(), lines.as_deref()) {
            (Some("100"), Some("40")) => "yes".to_string(),
            (Some(c), Some(l)) => format!("no (columns {c}, lines {l})"),
            _ => "no answer (mode con output not found)".into(),
        },
    );
    a.kill();
    b.kill();
}

/// `facts count <n>`: prints `L<k>E` lines, about one per millisecond for
/// `n` ms, then `COUNT-DONE <k>`.
pub fn count_program(args: &[String]) {
    use std::io::Write;
    let total: u64 = args.first().and_then(|a| a.parse().ok()).unwrap_or(5000);
    let start = std::time::Instant::now();
    let out = std::io::stdout();
    let mut out = out.lock();
    let mut k = 0u64;
    while start.elapsed() < Duration::from_millis(total) {
        let due = start.elapsed().as_millis() as u64;
        while k < due {
            k += 1;
            let _ = write!(out, "L{k}E\r\n");
        }
        let _ = out.flush();
        std::thread::sleep(Duration::from_millis(1));
    }
    let _ = write!(out, "COUNT-DONE {k}\r\n");
    let _ = out.flush();
}
