//! Tests of the figures: the pure parsers and conversions with fixtures
//! (they run on every system), the processor arithmetic, and a sampler of
//! the machine the tests run on.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::parse::{self, PowerSupply};
use crate::*;

/// `/proc/stat` of a four-processor machine.
const PROC_STAT: &str = "\
cpu  10132153 290696 3084719 46828483 16683 0 25195 0 175628 0
cpu0 1393280 32966 572056 13343292 6130 0 17875 0 23933 0
cpu1 1335260 26786 520355 13483770 5000 0 1543 0 27213 0
cpu2 3816612 154063 1166016 9965000 3048 0 4196 0 61640 0
cpu3 3587001 76881 826292 10036421 2505 0 1581 0 62842 0
intr 1462898 21 9 0 0 0 0 3 0 1 0 0 0 0 0 0 0
ctxt 21233416
btime 1764950000
processes 128305
procs_running 2
procs_blocked 0
softirq 945261 0 410473 61 2853 85476 0 47 222853 0 223498
";

/// Broken, the machine-wide line would be missed or mixed with a single
/// processor's, or guest time would be counted twice.
#[test]
fn proc_stat_reads_the_machine_wide_line() {
    let t = parse::proc_stat(PROC_STAT).unwrap();
    let busy = 10_132_153 + 290_696 + 3_084_719 + 25_195;
    assert_eq!(t.busy, busy);
    assert_eq!(t.total, busy + 46_828_483 + 16_683);
}

/// Broken, a machine with many processors would be read from a single
/// processor's line, or a long file would be refused.
#[test]
fn proc_stat_with_256_processors() {
    let mut text = String::from("cpu  2560 0 2560 25600 0 0 0 0 0 0\n");
    for i in 0..256 {
        text.push_str(&format!("cpu{i} 10 0 10 100 0 0 0 0 0 0\n"));
    }
    text.push_str("intr 0\nctxt 0\n");
    assert_eq!(text.lines().count(), 259);
    let t = parse::proc_stat(&text).unwrap();
    assert_eq!((t.busy, t.total), (5120, 30_720));
}

/// Broken, an old kernel (four fields) would give no figure, or a broken
/// file would give a wrong one instead of none.
#[test]
fn proc_stat_missing_fields_and_absurd_numbers() {
    let t = parse::proc_stat("cpu 1 2 3 4\n").unwrap();
    assert_eq!((t.busy, t.total), (6, 10));
    for bad in [
        "",
        "cpu0 1 2 3 4 5 6 7 8\n",
        "cpu 1 2 3\n",
        "cpu 1 2 x 4 5\n",
        "cpu -1 2 3 4\n",
        "cpu +1 2 3 4\n",
        "cpu 99999999999999999999999 2 3 4\n",
    ] {
        assert_eq!(parse::proc_stat(bad), None, "{bad:?}");
    }
    let max = u64::MAX;
    let t = parse::proc_stat(&format!("cpu {max} {max} {max} {max} {max}\n")).unwrap();
    assert_eq!((t.busy, t.total), (u64::MAX, u64::MAX));
}

/// Broken, processor use would be off, would pass 100 %, or would show a
/// figure when no time passed or a counter was reset.
#[test]
fn permille_between_two_readings() {
    let a = CpuTicks::new(100, 900);
    assert_eq!(permille(a, CpuTicks::new(150, 950)), Some(500));
    assert_eq!(permille(a, CpuTicks::new(100, 1000)), Some(0));
    assert_eq!(permille(a, CpuTicks::new(200, 900)), Some(1000));
    // Rounded to the nearest thousandth.
    assert_eq!(permille(a, CpuTicks::new(101, 2899)), Some(1));
    assert_eq!(permille(a, CpuTicks::new(100, 2899)), Some(0));
    assert_eq!(permille(a, a), None);
    // Backwards: a reset.
    assert_eq!(permille(a, CpuTicks::new(10, 10)), None);
    // Busy going back while the total grows (iowait moving): never above
    // the total, never negative.
    assert_eq!(permille(a, CpuTicks::new(90, 1000)), Some(0));
    // Large counters do not overflow.
    let big = CpuTicks::new(u64::MAX / 2, u64::MAX / 4);
    let later = CpuTicks {
        busy: big.busy + 3,
        total: big.total + 4,
    };
    assert_eq!(permille(big, later), Some(750));
}

/// Broken, processor use on macOS would read none or a huge figure each
/// time a 32-bit tick counter wraps.
#[test]
fn permille_across_a_counter_wrap() {
    let (mut busy, mut idle) = (Wide::default(), Wide::default());
    let first = CpuTicks::new(busy.push(u32::MAX - 99), idle.push(u32::MAX - 299));
    // 300 ticks later: busy wrapped after 100, idle after 300.
    let next = CpuTicks::new(busy.push(100), idle.push(100));
    assert_eq!(next.busy - first.busy, 200);
    assert_eq!(next.total - first.total, 200 + 400);
    assert_eq!(permille(first, next), Some(333));
    // And keeps growing over a second wrap.
    let mut w = Wide::default();
    w.push(u32::MAX);
    w.push(10);
    assert_eq!(w.push(u32::MAX), u64::from(u32::MAX) * 2 + 1);
}

/// Broken, a load average would be misread, rounded wrongly, or an absurd
/// value would become a figure.
#[test]
fn loadavg_parses_and_refuses_absurd_values() {
    let l = parse::loadavg("0.52 0.58 0.59 2/1234 5678\n").unwrap();
    assert_eq!((l.one, l.five, l.fifteen), (52, 58, 59));
    let l = parse::loadavg("12.345 1.5 300 1/1 1").unwrap();
    assert_eq!((l.one, l.five, l.fifteen), (1235, 150, 30_000));
    for bad in [
        "",
        "0.52 0.58",
        "1e400 0 0",
        "-1.00 0 0",
        "NaN 0 0",
        "0..5 0 0",
        ".5 0 0",
        "99999999999.00 0 0",
    ] {
        assert_eq!(parse::loadavg(bad), None, "{bad:?}");
    }
}

const MEMINFO: &str = "\
MemTotal:       16318412 kB
MemFree:         1211224 kB
MemAvailable:    9842816 kB
Buffers:          612340 kB
Cached:          7854212 kB
SwapCached:        11264 kB
SwapTotal:       8388604 kB
SwapFree:        8120316 kB
HugePages_Total:       0
Hugepagesize:       2048 kB
";

/// Broken, memory or swap would be read in the wrong unit or from the
/// wrong line.
#[test]
fn meminfo_ordinary() {
    let (m, s) = parse::meminfo(MEMINFO);
    assert_eq!(m, Some(Space::new(16_318_412 * 1024, 9_842_816 * 1024)));
    assert_eq!(s, Some(Space::new(8_388_604 * 1024, 8_120_316 * 1024)));
    assert_eq!(m.unwrap().used(), (16_318_412 - 9_842_816) * 1024);
}

/// Broken, a kernel before 3.14 (no `MemAvailable`) would show no memory,
/// a machine without swap would show an empty swap, or a broken file would
/// show a figure.
#[test]
fn meminfo_missing_fields_and_absurd_numbers() {
    let old = "MemTotal: 1000 kB\nMemFree: 100 kB\nBuffers: 50 kB\nCached: 250 kB\n";
    assert_eq!(
        parse::meminfo(old),
        (Some(Space::new(1000 * 1024, 400 * 1024)), None)
    );
    let no_swap = "MemTotal: 1000 kB\nMemAvailable: 10 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n";
    assert_eq!(parse::meminfo(no_swap).1, None);
    assert_eq!(parse::meminfo("MemAvailable: 10 kB\n"), (None, None));
    assert_eq!(parse::meminfo(""), (None, None));
    // More available than there is: cut to the total.
    let over = "MemTotal: 10 kB\nMemAvailable: 99 kB\n";
    assert_eq!(
        parse::meminfo(over).0,
        Some(Space::new(10 * 1024, 10 * 1024))
    );
    // Overflowing bytes, a wrong unit, a sign: no figure.
    for bad in [
        "MemTotal: 18446744073709551615 kB\nMemAvailable: 1 kB\n",
        "MemTotal: 1000 MB\nMemAvailable: 1 kB\n",
        "MemTotal: -1000 kB\nMemAvailable: 1 kB\n",
        "MemTotal: 0 kB\nMemAvailable: 0 kB\n",
    ] {
        assert_eq!(parse::meminfo(bad).0, None, "{bad:?}");
    }
}

/// Broken, uptime would be misread or an absurd text would give a figure.
#[test]
fn uptime_whole_seconds() {
    assert_eq!(parse::uptime("12345.67 54321.00\n"), Some(12_345));
    assert_eq!(parse::uptime("7 1"), Some(7));
    for bad in ["", "x 1", "-5.0 1", "1.x 2", "99999999999999999999999.1 0"] {
        assert_eq!(parse::uptime(bad), None, "{bad:?}");
    }
}

const BAT0: &str = "\
POWER_SUPPLY_NAME=BAT0
POWER_SUPPLY_TYPE=Battery
POWER_SUPPLY_STATUS=Discharging
POWER_SUPPLY_PRESENT=1
POWER_SUPPLY_TECHNOLOGY=Li-poly
POWER_SUPPLY_ENERGY_FULL=50000000
POWER_SUPPLY_ENERGY_NOW=28500000
POWER_SUPPLY_CAPACITY=57
";
const AC: &str = "POWER_SUPPLY_NAME=AC\nPOWER_SUPPLY_TYPE=Mains\nPOWER_SUPPLY_ONLINE=0\n";
const MOUSE: &str = "\
POWER_SUPPLY_NAME=hidpp_battery_0
POWER_SUPPLY_TYPE=Battery
POWER_SUPPLY_SCOPE=Device
POWER_SUPPLY_STATUS=Discharging
POWER_SUPPLY_CAPACITY=5
";

/// Broken, a laptop's battery would be missed, a mains adapter or a
/// mouse's battery taken for the machine's, or a desktop given a battery.
#[test]
fn batteries_from_uevent_files() {
    let supplies: Vec<PowerSupply> = [AC, BAT0, MOUSE].map(parse::power_uevent).to_vec();
    assert_eq!(
        parse::combine_batteries(&supplies),
        Some(Battery {
            percent: 57,
            state: BatteryState::Discharging
        })
    );
    let desktop: Vec<PowerSupply> = [AC, MOUSE].map(parse::power_uevent).to_vec();
    assert_eq!(parse::combine_batteries(&desktop), None);
    assert_eq!(parse::combine_batteries(&[]), None);
    let gone = parse::power_uevent(&BAT0.replace("PRESENT=1", "PRESENT=0"));
    assert_eq!(parse::combine_batteries(&[gone]), None);
}

/// Broken, two batteries would be shown as one of them, the state words
/// misread, or an absurd capacity shown above 100.
#[test]
fn two_batteries_states_and_absurd_values() {
    let a = parse::power_uevent(
        "POWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_STATUS=Charging\n\
         POWER_SUPPLY_ENERGY_NOW=10\nPOWER_SUPPLY_ENERGY_FULL=40\nPOWER_SUPPLY_CAPACITY=25\n",
    );
    let b = parse::power_uevent(
        "POWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_STATUS=Not charging\n\
         POWER_SUPPLY_ENERGY_NOW=50\nPOWER_SUPPLY_ENERGY_FULL=60\nPOWER_SUPPLY_CAPACITY=83\n",
    );
    assert_eq!(b.status, Some(BatteryState::NotCharging));
    // (10 + 50) / (40 + 60) = 60 %.
    assert_eq!(
        parse::combine_batteries(&[a.clone(), b.clone()]),
        Some(Battery {
            percent: 60,
            state: BatteryState::Charging
        })
    );
    // Without energy figures: the charge, then the mean of the percents.
    let no_energy = |p: &PowerSupply| PowerSupply {
        energy: None,
        ..p.clone()
    };
    assert_eq!(
        parse::combine_batteries(&[no_energy(&a), no_energy(&b)]).map(|x| x.percent),
        Some(54)
    );
    let full = |p: &PowerSupply| PowerSupply {
        status: Some(BatteryState::Full),
        ..p.clone()
    };
    assert_eq!(
        parse::combine_batteries(&[full(&a), full(&b)]).map(|x| x.state),
        Some(BatteryState::Full)
    );
    assert_eq!(
        parse::combine_batteries(&[full(&a), b.clone()]).map(|x| x.state),
        Some(BatteryState::NotCharging)
    );
    let odd = parse::power_uevent(
        "POWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_STATUS=Weird\nPOWER_SUPPLY_CAPACITY=250\n",
    );
    assert_eq!(
        parse::combine_batteries(&[odd]),
        Some(Battery {
            percent: 100,
            state: BatteryState::Unknown
        })
    );
    let zero_full = parse::power_uevent(
        "POWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_ENERGY_NOW=5\nPOWER_SUPPLY_ENERGY_FULL=0\n",
    );
    assert_eq!(
        parse::combine_batteries(&[zero_full.clone(), zero_full]),
        None
    );
}

/// Broken, Windows would show a battery on a desktop, a charge of 255 %,
/// or the wrong state.
#[test]
fn windows_power_status() {
    let w = parse::windows_power;
    assert_eq!(w(1, 128, 255), None);
    assert_eq!(w(1, 255, 255), None);
    assert_eq!(
        w(0, 1, 80),
        Some(Battery {
            percent: 80,
            state: BatteryState::Discharging
        })
    );
    assert_eq!(
        w(1, 8 | 1, 70).map(|b| b.state),
        Some(BatteryState::Charging)
    );
    assert_eq!(w(1, 1, 100).map(|b| b.state), Some(BatteryState::Full));
    assert_eq!(
        w(1, 1, 95).map(|b| b.state),
        Some(BatteryState::NotCharging)
    );
    assert_eq!(
        w(255, 255, 40).map(|b| b.state),
        Some(BatteryState::Unknown)
    );
    assert_eq!(w(0, 2, 180).map(|b| b.percent), Some(100));
}

/// Broken, Windows swap would count memory as swap, pass its total, or
/// show swap on a machine without page files.
#[test]
fn windows_swap_estimate() {
    const G: u64 = 1 << 30;
    // 16 GiB memory (6 free), commit limit 20 GiB (8 free): 4 GiB of page
    // files, commit used 12 GiB, memory used 10 GiB: 2 GiB of swap used.
    assert_eq!(
        parse::windows_swap(16 * G, 6 * G, 20 * G, 8 * G),
        Some(Space::new(4 * G, 2 * G))
    );
    assert_eq!(parse::windows_swap(16 * G, 6 * G, 16 * G, 6 * G), None);
    assert_eq!(parse::windows_swap(16 * G, 6 * G, 8 * G, G), None);
    // More commit than memory and page files together: all used, no more.
    assert_eq!(
        parse::windows_swap(16 * G, 0, 20 * G, 0),
        Some(Space::new(4 * G, 0))
    );
}

/// Broken, a macOS load average would be misread, or an absurd one given
/// as a figure.
#[test]
fn hundredths_of_a_float() {
    assert_eq!(hundredths(0.52), Some(52));
    assert_eq!(hundredths(0.005), Some(1));
    assert_eq!(hundredths(0.0), Some(0));
    for bad in [f64::NAN, f64::INFINITY, -0.5, 1e12] {
        assert_eq!(hundredths(bad), None, "{bad}");
    }
}

/// Broken, a free part above the total would show negative use.
#[test]
fn space_free_never_exceeds_total() {
    assert_eq!(
        Space::new(10, 20),
        Space {
            total: 10,
            free: 10
        }
    );
    assert_eq!(Space::new(10, 4).used(), 6);
    assert_eq!(Space::default().used(), 0);
}

/// Broken, a sampler could not move to the thread that runs it.
#[test]
fn a_sampler_moves_between_threads() {
    fn send<T: Send>() {}
    send::<Sampler>();
    send::<Sample>();
}

/// Broken, more than four folders would be read (each read may block), or
/// a change of what is read would lose processor use for a sample.
#[test]
fn disks_are_capped_and_reconfigure_keeps_the_processor_baseline() {
    let five: Vec<PathBuf> = (0..5).map(|i| PathBuf::from(format!("d{i}"))).collect();
    let mut s = Sampler::new(What::NONE, five.clone());
    assert_eq!(s.disks().len(), MAX_DISKS);
    s.reconfigure(What::ALL, five);
    assert_eq!((s.disks().len(), s.what()), (MAX_DISKS, What::ALL));
    s.last_cpu = Some(CpuTicks::new(1, 1));
    s.reconfigure(What::ALL, vec![]);
    assert!(s.last_cpu.is_some());
    s.reconfigure(What::NONE, vec![]);
    assert!(s.last_cpu.is_none());
    assert!(What::ALL.any() && !What::NONE.any());
    let nothing = s.sample();
    assert_eq!(nothing, Sample::default());
}

/// Broken, the machine the tests run on would give no figure where its
/// system has one, the first sample would claim processor use, or a
/// folder that does not exist would fail the sample.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn a_sampler_reads_this_machine() {
    let missing = std::env::temp_dir().join("no-such-folder-for-the-figures-test");
    let mut s = Sampler::new(What::ALL, vec![std::env::temp_dir(), missing.clone()]);
    let first = s.sample();
    assert_eq!(first.cpu_permille, None);
    assert!(first.memory.is_some_and(|m| m.total > 0), "{first:?}");
    assert!(first.uptime_secs.is_some_and(|u| u > 0), "{first:?}");
    // Windows keeps no load average.
    let load_expected = cfg!(unix);
    assert!(first.load.is_some() == load_expected, "{first:?}");
    assert_eq!(first.disks.len(), 2);
    assert!(first.disks[0].space.is_some_and(|d| d.total > 0));
    assert_eq!(first.disks[1].path, missing);
    assert_eq!(first.disks[1].space, None);
    if let Some(b) = first.battery {
        assert!(b.percent <= 100);
    }
    // Processor use comes once the counters have moved (a tick is 10 ms
    // on Linux, about 16 ms on Windows).
    let end = Instant::now() + Duration::from_secs(5);
    let cpu = loop {
        if let Some(p) = s.sample().cpu_permille {
            break p;
        }
        assert!(Instant::now() < end, "no processor use within 5 s");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(cpu <= 1000);
}
