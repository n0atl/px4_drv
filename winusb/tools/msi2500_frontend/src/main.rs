//! msi2500_frontend: RSP1 互換機の helper。
//!
//! 現在のサブコマンド:
//!   capture [--seconds N] [--out PATH|-] [--freq HZ] [--gain DB] [--bw HZ] [--frontend default|sdrplay] [--index N]
//!     8,126,984 S/s・384 形式で取り込み、開始区間を除いた生ブロック (1024 バイト単位) を書き出す。
//!     毎秒の統計を標準エラーへ出す。終了コード: 0 正常、2 引数の誤り、3 デバイスの失敗。
//!   live [--seconds N] [--channel N] [--input RAW_BLOCKS_FILE] [--ts PATH] [--ts-a PATH] [--ts-b PATH] [--viterbi-threads N] [--priority normal|high]
//!     取り込みから OFDM 復調と A・B 階層の誤り訂正までを別スレッドで実時間に処理し、毎秒の統計と CPU 使用率を出す。
//!     --ts は A・B 階層を多重フレームの位置に従って再多重した TS、--ts-a と --ts-b は階層ごとの TS。
//!     --input を指定すると機器の代わりに capture の生ブロックファイルを読む。終了コード: 0 正常、2 引数の誤り、3 デバイスの失敗。
//!     --system j83b で J.83 Annex B (256QAM、5.6 Msps) を受信する。周波数は --freq HZ か --hch N (H001〜H105) で指定し、
//!     --ts に TS を書き出す。--pll は判定帰還 PLL の帯域の倍率。
//!   serve --path DEVICE_PATH|--index N --frequency HZ [--system isdbt|j83b] [--gain DB] [--viterbi-threads N]
//!     DriverHost_PX4 から起動される形。標準出力へ RTL-SDR の helper と同じ形式のフレーム (hostproto) で
//!     再多重した TS と状態を出し、標準入力の終わりで停止する。終了コード: 0 正常、1 失敗、2 引数の誤り。
//!   serve --stdin --frequency HZ [--system isdbt|j83b] [--gain DB] [--viterbi-threads N]
//!     Linux の px4-cused から起動される形。USB は px4-cused が持ち、標準入力で capture と同じ生ブロック
//!     (1024 バイト単位) を受ける。標準入力の終わりで停止する。出力と終了コードは --path の場合と同じ。
//!   ops --frequency HZ [--system isdbt|j83b] [--gain DB]
//!     px4-cused が送る MSi2500 の制御転送の列を出す。1 行が 1 回の制御転送 (bmRequestType 0x40) で、
//!     「setup 要求 wValue wIndex」は取り込みの前、「stop 要求 wValue wIndex」は停止要求の後に送る (16 進数)。
//!   serve-s1ud [--pll X] [--system j83b|j83c64|j83c256]
//!     DriverHost_PX4 の PX-S1UD の実装から起動される形。標準入力で PX-S1UD の IQ のブロック (s1ud.rs) を受け、
//!     J.83B (既定) か J.83 Annex C の 64QAM・256QAM を復調して serve と同じ形式のフレームを標準出力へ出す。
//!     標準入力の終わりで停止する。
//!   demod RAW_BLOCKS_FILE [TS_OUT_B]
//!     capture の生ブロックを OFDM 復調と誤り訂正にかけ、MER、RS の訂正結果、段ごとの処理時間を出す。
//!     TS_OUT_B を指定すると B 階層の TS を書き出す。終了コード: 0 TMCC と制御キャリヤーを確認、1 未確認、2 入力の誤り。

// MSi2500 の USB を使うサブコマンド (capture、live、serve の --path) は Windows だけ。
// Linux では serve の --stdin、ops、PX-S1UD の serve-s1ud、demod を使う
#![cfg_attr(not(windows), allow(dead_code, unused_imports))]

use msi2500_frontend::blocks::{BlockCounter, BlockState};
use msi2500_frontend::regs::{Format, FrontEnd, IfMode, Tuner};
#[cfg(windows)]
use msi2500_frontend::usb::{capture_with, CaptureLimits, CaptureStats, Device, Transfer, SDRPLAY_INTERFACE_GUID};

/// Linux では USB を px4-cused が持つため、転送方式の指定は受け付けるだけで使わない
#[cfg(not(windows))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Transfer {
    Isoch,
    Bulk,
}
use std::io::Write;
use std::time::Instant;

const SAMPLE_RATE: u32 = 8_126_984;

struct Args {
    seconds: f64,
    out: Option<String>,
    freq: u32,
    gain: i32,
    bw: u32,
    front_end: FrontEnd,
    index: u32,
    // live だけが使う
    input: Option<String>,
    ts_a: Option<String>,
    ts_b: Option<String>,
    ts_mux: Option<String>,
    viterbi_threads: usize,
    high_priority: bool,
    transfer: Transfer,
    /// J.83 Annex B を受信する (live と serve)
    j83b: bool,
    /// J.83B の判定帰還 PLL の帯域の倍率
    pll: f32,
}

/// UHF 13〜62ch の中心周波数 (473 + 1/7 MHz から 6 MHz 間隔)
fn uhf_channel_hz(ch: u32) -> Option<u32> {
    (13..=62).contains(&ch).then(|| 473_142_857 + (ch - 13) * 6_000_000)
}

/// スカパー！プレミアムサービス光の H001〜H105 の中心周波数 (93.25 MHz から 6.5 MHz 間隔、BonDriver_PX4-J83B.ChSet.txt と同じ)
fn hch_hz(ch: u32) -> Option<u32> {
    (1..=105).contains(&ch).then(|| 93_250_000 + (ch - 1) * 6_500_000)
}

/// J.83B で受け付ける周波数 (H001〜H105 と、地域によるずれを含む範囲)
const J83B_RANGE: std::ops::RangeInclusive<u32> = 90_000_000..=775_000_000;

fn parse_system(v: &str) -> Result<bool, String> {
    match v {
        "isdbt" => Ok(false),
        "j83b" => Ok(true),
        x => Err(format!("unknown --system {x} (isdbt or j83b)")),
    }
}

fn parse_transfer(v: &str) -> Result<Transfer, String> {
    match v {
        "isoch" => Ok(Transfer::Isoch),
        "bulk" => Ok(Transfer::Bulk),
        x => Err(format!("unknown --transfer {x} (isoch or bulk)")),
    }
}

#[cfg(windows)]
fn parse(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args {
        seconds: 10.0, out: None, freq: 473_142_857, gain: 40, bw: 6_000_000, front_end: FrontEnd::Default, index: 0,
        input: None, ts_a: None, ts_b: None, ts_mux: None,
        viterbi_threads: std::thread::available_parallelism().map(|n| n.get().min(4)).unwrap_or(2),
        high_priority: false,
        transfer: Transfer::Isoch,
        j83b: false,
        pll: 1.0,
    };
    while let Some(k) = it.next() {
        let mut v = || it.next().ok_or(format!("{k} needs a value"));
        match k.as_str() {
            "--system" => a.j83b = parse_system(&v()?)?,
            "--hch" => {
                let ch: u32 = v()?.parse().map_err(|e| format!("--hch: {e}"))?;
                a.freq = hch_hz(ch).ok_or("--hch must be 1..105")?;
            }
            "--pll" => a.pll = v()?.parse().map_err(|e| format!("--pll: {e}"))?,
            "--seconds" => a.seconds = v()?.parse().map_err(|e| format!("--seconds: {e}"))?,
            "--out" => a.out = Some(v()?),
            "--freq" => a.freq = v()?.parse().map_err(|e| format!("--freq: {e}"))?,
            "--channel" => {
                let ch: u32 = v()?.parse().map_err(|e| format!("--channel: {e}"))?;
                a.freq = uhf_channel_hz(ch).ok_or("--channel must be 13..62")?;
            }
            "--input" => a.input = Some(v()?),
            "--ts-a" => a.ts_a = Some(v()?),
            "--ts-b" => a.ts_b = Some(v()?),
            "--ts" => a.ts_mux = Some(v()?),
            "--viterbi-threads" => a.viterbi_threads = v()?.parse().map_err(|e| format!("--viterbi-threads: {e}"))?,
            "--transfer" => a.transfer = parse_transfer(&v()?)?,
            "--priority" => {
                a.high_priority = match v()?.as_str() {
                    "normal" => false,
                    "high" => true,
                    x => return Err(format!("unknown --priority {x}")),
                }
            }
            "--gain" => a.gain = v()?.parse().map_err(|e| format!("--gain: {e}"))?,
            "--bw" => a.bw = v()?.parse().map_err(|e| format!("--bw: {e}"))?,
            "--index" => a.index = v()?.parse().map_err(|e| format!("--index: {e}"))?,
            "--frontend" => {
                a.front_end = match v()?.as_str() {
                    "default" => FrontEnd::Default,
                    "sdrplay" => FrontEnd::SdrPlay,
                    x => return Err(format!("unknown --frontend {x}")),
                }
            }
            x => return Err(format!("unknown argument {x}")),
        }
    }
    if !(0..=102).contains(&a.gain) {
        return Err("--gain must be 0..102".into());
    }
    if a.j83b && !J83B_RANGE.contains(&a.freq) {
        return Err("--system j83b needs --freq in 90..775 MHz or --hch".into());
    }
    if !(0.1..=20.0).contains(&a.pll) {
        return Err("--pll must be 0.1..20".into());
    }
    Ok(a)
}

/// 8,126,984 S/s・384 形式・ゼロ IF の設定列
fn tuner_setup(a: &Args) -> Vec<msi2500_frontend::regs::Op> {
    let mut t = Tuner::new();
    t.front_end = a.front_end;
    t.format_auto = false;
    t.format = Format::S384;
    t.rate = SAMPLE_RATE;
    t.freq = a.freq;
    t.if_mode = IfMode::Zero;
    let _ = t.set_bandwidth(a.bw);
    let _ = t.set_tuner_gain(a.gain);
    t.configure_sequence()
}

#[cfg(windows)]
fn run_capture(a: Args) -> i32 {
    let setup = tuner_setup(&a);

    let dev = match Device::open(&SDRPLAY_INTERFACE_GUID, a.index) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("[capture] open failed: {e}");
            return 3;
        }
    };
    eprintln!("[capture] {} freq={} gain={} bw={} frontend={:?} writes={}", dev.path, a.freq, a.gain, a.bw, a.front_end, setup.len());
    let mut out: Option<Box<dyn Write>> = match a.out.as_deref() {
        None => None,
        Some("-") => Some(Box::new(std::io::BufWriter::with_capacity(1 << 20, std::io::stdout()))),
        Some(p) => Some(Box::new(std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(p).expect("output")))),
    };
    let mut counter = BlockCounter::new(Format::S384.samples_per_block());
    let mut stats = CaptureStats::default();
    let t0 = Instant::now();
    let mut next_report = 1.0f64;
    let mut write_failed = false;
    let r = capture_with(a.transfer, &dev, &setup, &CaptureLimits::default(), &mut stats, |blk, st| {
        let prev_blocks = counter.blocks;
        let state = counter.push(blk);
        let addr = u32::from_le_bytes([blk[0], blk[1], blk[2], blk[3]]);
        match state {
            BlockState::Gap(n) => eprintln!("[capture] gap: {n} samples lost at {:.3}s (block {prev_blocks}, counter 0x{addr:08x})", t0.elapsed().as_secs_f64()),
            BlockState::Backward => eprintln!("[capture] counter went backward at {:.3}s (block {prev_blocks}, counter 0x{addr:08x})", t0.elapsed().as_secs_f64()),
            _ => {}
        }
        if state != BlockState::Startup {
            if let Some(w) = out.as_mut() {
                if w.write_all(blk).is_err() {
                    write_failed = true;
                    return false;
                }
            }
        }
        let el = t0.elapsed().as_secs_f64();
        if el >= next_report {
            next_report += 1.0;
            eprintln!("[capture] t={el:7.2}s blocks={} startup={} lost={} gaps={} backward={} bad_packets={} transfer_errors={} empty={}/{}",
                counter.blocks, counter.startup_blocks, counter.lost_samples, counter.gaps, counter.backward,
                st.bad_packets, st.transfer_errors, st.empty_packets, st.packets);
        }
        el < a.seconds
    });
    if let Some(mut w) = out {
        let _ = w.flush();
    }
    let el = t0.elapsed().as_secs_f64();
    let rate = counter.blocks as f64 * 384.0 / el.max(1e-9);
    eprintln!("[capture] total: {:.2}s blocks={} samples={} startup_blocks={} lost={} gaps={} backward={} bad_packets={} odd_packets={} transfer_errors={} max_submit_gap_ms={:.1} mean_rate={:.0}",
        el, counter.blocks, counter.blocks * 384, counter.startup_blocks, counter.lost_samples, counter.gaps, counter.backward,
        stats.bad_packets, stats.odd_packets, stats.transfer_errors, stats.max_submit_gap_us as f64 / 1e3, rate);
    match r {
        Ok(()) if !write_failed => 0,
        Ok(()) => {
            eprintln!("[capture] output write failed");
            3
        }
        Err(e) => {
            eprintln!("[capture] stopped: {e}");
            3
        }
    }
}

/// 録画した生ブロック (capture --out の出力) を OFDM 復調と誤り訂正にかけ、同期・TMCC・MER・RS の結果を
/// 信号 1 秒ごとに出す。ts_out を指定すると B 階層の TS (188 バイト単位) を書き出す。
fn run_demod(path: &str, ts_out: Option<&str>) -> i32 {
    use msi2500_frontend::fecstream::LayerPipe;
    use msi2500_frontend::ofdm::{Ofdm, FS, L};
    use msi2500_frontend::raw384::decode_block;
    use std::io::Read;
    let f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("[demod] {path}: {e}");
            return 2;
        }
    };
    let mut r = std::io::BufReader::with_capacity(1 << 20, f);
    // capture --out は開始区間を除いて書き出すため、ここでは開始区間を設けずに連続性だけを確かめる
    let mut counter = BlockCounter::with_startup_run(384, 1);
    let mut ofdm = Ofdm::new();
    let mut blk = vec![0u8; 1024];
    let mut batch = Vec::with_capacity(256 * 384);
    let (mut symbols, mut segments) = (0u64, 1u32);
    let mut pipes: Option<(LayerPipe, LayerPipe)> = None;
    let mut done_stats = Vec::new();
    let mut ts_file = ts_out.map(|p| std::io::BufWriter::new(std::fs::File::create(p).expect("ts output")));
    let (mut ts_a, mut ts_b) = (Vec::new(), Vec::new());
    let sym_rate = FS / L as f64;
    let t0 = Instant::now();
    // 同じスレッドで順に処理するため、段ごとの時間を分けて実時間との比を出す
    // 誤り訂正の時間は、同期の捕捉 (初回だけ多数の RS 検査をする) を含む区間と、捕捉後の定常区間に分ける
    let (mut ofdm_time, mut fec_time) = (0f64, 0f64);
    let (mut steady_time, mut steady_symbols) = (0f64, 0u64);
    loop {
        let end = r.read_exact(&mut blk).is_err();
        if !end {
            if let BlockState::Gap(_) | BlockState::Backward = counter.push(&blk) {
                // 不連続の前後をつながず、状態をすべて作り直す
                eprintln!("[demod] discontinuity at block {}; resetting OFDM state", counter.blocks);
                ofdm = Ofdm::new();
                batch.clear();
                segments += 1;
                if let Some((a, b)) = pipes.take() {
                    done_stats.push((a.post.stats, b.post.stats));
                }
            }
            decode_block(&blk, &mut batch);
        }
        if batch.len() >= 256 * 384 || (end && !batch.is_empty()) {
            let t_ofdm = Instant::now();
            let syms = ofdm.push(&batch);
            ofdm_time += t_ofdm.elapsed().as_secs_f64();
            let t_fec = Instant::now();
            let steady = pipes.as_ref().is_some_and(|(a, b)| a.post.stats.acquired && b.post.stats.acquired);
            if steady {
                steady_symbols += syms.len() as u64;
            }
            for sym in syms {
                symbols += 1;
                if pipes.is_none() {
                    if let Some(t) = sym.tmcc {
                        let na = t.layers[0].nseg as usize;
                        let nb = t.layers[1].nseg as usize;
                        let sa: Vec<usize> = (0..na).collect();
                        let sb: Vec<usize> = (na..na + nb).collect();
                        // B 階層のビタビのスレッド数。4 を超えても処理時間はほとんど縮まなかった
                        let th = std::thread::available_parallelism().map(|n| n.get().min(4)).unwrap_or(2);
                        pipes = Some((LayerPipe::new(&t.layers[0], &sa, 1), LayerPipe::new(&t.layers[1], &sb, th)));
                    }
                }
                if let Some((pa, pb)) = pipes.as_mut() {
                    pa.push(&sym, &mut ts_a);
                    pb.push(&sym, &mut ts_b);
                    if let Some(w) = ts_file.as_mut() {
                        w.write_all(&ts_b).expect("ts write");
                    }
                    ts_a.clear();
                    ts_b.clear();
                }
                if symbols % 882 == 0 {
                    let s = &ofdm.stats;
                    eprintln!("[demod] signal={:7.2}s cfo={:+.1}Hz drift={:+.3}ppm res(d4={:+.4} f={:+.2}Hz pos={:+.2}) MER A/B={:.1}/{:.1}dB",
                        symbols as f64 / sym_rate, s.cfo_hz, s.drift_ppm, s.last_timing_residual, s.last_cfo_residual,
                        s.last_pos_error, s.mer_db[0], s.mer_db[1]);
                }
            }
            let dt = t_fec.elapsed().as_secs_f64();
            fec_time += dt;
            if steady {
                steady_time += dt;
            }
            batch.clear();
        }
        if end {
            break;
        }
    }
    if let Some(mut w) = ts_file {
        let _ = w.flush();
    }
    if let Some((a, b)) = pipes.take() {
        done_stats.push((a.post.stats, b.post.stats));
    }
    let mut unc = 0u64;
    for (i, (a, b)) in done_stats.iter().enumerate() {
        unc += a.uncorrectable + b.uncorrectable;
        eprintln!("[demod] segment {i}: B blocks={} clean={} corrected={} uncorrectable={} tei={} cc={} | A blocks={} corrected={} uncorrectable={} cc={}",
            b.blocks, b.clean, b.corrected, b.uncorrectable, b.tei, b.cc_errors, a.blocks, a.corrected, a.uncorrectable, a.cc_errors);
    }
    let s = &ofdm.stats;
    if unc > 0 {
        eprintln!("[demod] uncorrectable RS blocks: {unc}");
    }
    let signal = symbols as f64 / sym_rate;
    let steady_signal = steady_symbols as f64 / sym_rate;
    eprintln!("[demod] time: signal={signal:.2}s ofdm={ofdm_time:.2}s ({:.2}x) fec={fec_time:.2}s ({:.2}x) fec_after_sync={steady_time:.2}s for {steady_signal:.2}s ({:.2}x)",
        ofdm_time / signal.max(1e-9), fec_time / signal.max(1e-9), steady_time / steady_signal.max(1e-9));
    eprintln!("[demod] done: blocks={} symbols_out={symbols} segments={segments} ctrl_matches_center={:?} tmcc={:?} MER A/B={:.2}/{:.2}dB wall={:.2}s",
        counter.blocks, s.ctrl_matches_center, s.tmcc.map(|t| t.layers), s.mer_db[0], s.mer_db[1], t0.elapsed().as_secs_f64());
    if s.tmcc.is_some() && s.ctrl_matches_center == Some(true) { 0 } else { 1 }
}

/// 取り込み (または録画ファイル) から OFDM 復調と誤り訂正までを別スレッドで実時間に処理する。
#[cfg(windows)]
fn run_live(a: Args) -> i32 {
    use msi2500_frontend::live::{process_usage, Live, LiveConfig, LiveStats};
    let open_out = |p: &Option<String>| -> Result<Option<Box<dyn Write + Send>>, String> {
        match p {
            None => Ok(None),
            Some(p) => std::fs::File::create(p)
                .map(|f| Some(Box::new(std::io::BufWriter::with_capacity(1 << 20, f)) as Box<dyn Write + Send>))
                .map_err(|e| format!("{p}: {e}")),
        }
    };
    let (ts_out, ts_mux) = match (open_out(&a.ts_a), open_out(&a.ts_b), open_out(&a.ts_mux)) {
        (Ok(x), Ok(y), Ok(z)) => ([x, y], z),
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
            eprintln!("[live] {e}");
            return 2;
        }
    };
    let cfg = LiveConfig { viterbi_threads: a.viterbi_threads.max(1), raw_queue: 256, symbol_queue: 512, ts_out, ts_mux };
    let (live, mut feeder) = Live::start(cfg);
    let t0 = Instant::now();
    let (cpu0, _, _) = process_usage();
    let (mut last_t, mut last_cpu, mut next_report) = (0f64, cpu0, 1.0f64);
    let mut max_cores = 0f64;
    let mut max_ws = 0usize;
    let mut report = |live: &Live, force: bool| {
        let el = t0.elapsed().as_secs_f64();
        if !force && el < next_report {
            return;
        }
        next_report = el.floor() + 1.0;
        let (cpu, ws, private) = process_usage();
        let cores = (cpu - last_cpu) / (el - last_t).max(1e-9);
        (last_t, last_cpu) = (el, cpu);
        max_cores = max_cores.max(cores);
        max_ws = max_ws.max(ws);
        let s = live.stats.lock().unwrap().clone();
        let (fa, fb) = (s.layer_total(0), s.layer_total(1));
        eprintln!("[live] t={el:7.2}s signal={:7.2}s blocks={} lost={} gaps={} bridged={} overflow={} seg={} MER A/B={:.1}/{:.1}dB | B blk={} corr={} unc={} tei={} cc={} | A blk={} unc={} cc={} | cpu={cores:.2} ws={}MB private={}MB",
            s.symbols as f64 * L as f64 / FS, s.blocks, s.lost_samples, s.gaps, s.bridged, live.overflow_chunks(), s.segments,
            s.ofdm.mer_db[0], s.ofdm.mer_db[1], fb.blocks, fb.corrected, fb.uncorrectable, fb.tei, fb.cc_errors,
            fa.blocks, fa.uncorrectable, fa.cc_errors, ws >> 20, private >> 20);
    };
    use msi2500_frontend::ofdm::{FS, L};

    let mut device_error = None;
    if let Some(path) = &a.input {
        let f = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("[live] {path}: {e}");
                return 2;
            }
        };
        let mut r = std::io::BufReader::with_capacity(1 << 20, f);
        let mut blk = vec![0u8; 1024];
        while std::io::Read::read_exact(&mut r, &mut blk).is_ok() {
            feeder.push_wait(&blk);
            report(&live, false);
        }
    } else {
        let setup = tuner_setup(&a);
        let dev = match Device::open(&SDRPLAY_INTERFACE_GUID, a.index) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("[live] open failed: {e}");
                return 3;
            }
        };
        if a.high_priority {
            // 取り込みのスレッドは等時転送の完了を待って次の転送を出すため、他の処理より先に動かす
            use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
        }
        eprintln!("[live] {} freq={} gain={} viterbi_threads={} priority={} transfer={:?}", dev.path, a.freq, a.gain, a.viterbi_threads,
            if a.high_priority { "high" } else { "normal" }, a.transfer);
        let mut stats = CaptureStats::default();
        let r = capture_with(a.transfer, &dev, &setup, &CaptureLimits::default(), &mut stats, |blk, _| {
            feeder.push(blk);
            report(&live, false);
            t0.elapsed().as_secs_f64() < a.seconds
        });
        if let Err(e) = r {
            eprintln!("[live] capture stopped: {e}");
            device_error = Some(e);
        }
        eprintln!("[live] usb: transfers={} packets={} bad_packets={} odd_packets={} transfer_errors={} last_error=0x{:x} unwritten_blocks={} max_submit_gap_ms={:.1}",
            stats.transfers, stats.packets, stats.bad_packets, stats.odd_packets, stats.transfer_errors, stats.last_error, stats.unwritten_blocks,
            stats.max_submit_gap_us as f64 / 1e3);
    }
    let wall_in = t0.elapsed().as_secs_f64();
    let overflow = live.overflow_chunks();
    let fin: LiveStats = live.finish(feeder);
    let wall = t0.elapsed().as_secs_f64();
    let (cpu, _, _) = process_usage();
    let signal = fin.symbols as f64 * L as f64 / FS;
    for (li, name) in [(1, "B"), (0, "A")] {
        let f = fin.layer_total(li);
        eprintln!("[live] total {name}: blocks={} clean={} corrected={} ({} bytes) uncorrectable={} tei={} cc={} packets={}{}",
            f.blocks, f.clean, f.corrected, f.corrected_bytes, f.uncorrectable, f.tei, f.cc_errors, f.packets,
            if fin.write_failed[li] { " (TS write failed)" } else { "" });
    }
    let m = &fin.remux;
    eprintln!("[live] remux: frames={} packets={} late={} untagged={} forced={} partial_frames={}{}",
        m.frames, m.packets, m.late, m.untagged, m.forced, m.partial_frames, if fin.write_failed[2] { " (TS write failed)" } else { "" });
    eprintln!("[live] done: input={wall_in:.2}s drain={:.2}s signal={signal:.2}s blocks={} startup={} lost={} gaps={} bridged={} erased_symbols={} backward={} overflow_chunks={overflow} segments={} cpu_mean={:.2} cpu_max={max_cores:.2} ws_max={}MB",
        wall - wall_in, fin.blocks, fin.startup_blocks, fin.lost_samples, fin.gaps, fin.bridged, fin.ofdm.erased_symbols, fin.backward, fin.segments,
        (cpu - cpu0) / wall.max(1e-9), max_ws >> 20);
    if device_error.is_some() { 3 } else { 0 }
}

/// J.83B の 1 行の統計
fn j83b_line(s: &msi2500_frontend::live_j83b::J83bLiveStats) -> String {
    let f = s.fec_total();
    let q = &s.qam;
    format!(
        "signal={:7.2}s blocks={} lost={} gaps={} bridged={} seg={} clip={:.1e} MER={:.1}dB dd={} restarts={} timing={:+.2}ppm carrier={:+.0}Hz | frames={} sync_loss={} acq={} ctrl_rej={} | RS blk={} corr={} unc={} | pkt={} cs_err={} pkt_sync_loss={} tei={} cc={}",
        s.signal_s(), s.blocks, s.lost_samples, s.gaps, s.bridged, s.segments, s.clipped as f64 / s.samples.max(1) as f64,
        q.mer_db, q.dd as u8, q.restarts, q.timing_ppm, q.carrier_hz,
        f.frames, f.frame_sync_losses, f.acquisitions, f.control_word_rejects, f.rs_blocks, f.rs_corrected, f.rs_uncorrectable,
        s.ts_packets, f.checksum_errors, f.packet_sync_losses, s.tei, s.cc_errors
    )
}

/// J.83B の受信を取り込み (または録画ファイル) から TS まで実時間に処理する。
#[cfg(windows)]
fn run_live_j83b(a: Args) -> i32 {
    use msi2500_frontend::live::process_usage;
    use msi2500_frontend::live_j83b::{J83bLive, J83bLiveConfig};
    let ts_out: Option<Box<dyn Write + Send>> = match &a.ts_mux {
        None => None,
        Some(p) => match std::fs::File::create(p) {
            Ok(f) => Some(Box::new(std::io::BufWriter::with_capacity(1 << 20, f))),
            Err(e) => {
                eprintln!("[live] {p}: {e}");
                return 2;
            }
        },
    };
    if a.ts_a.is_some() || a.ts_b.is_some() {
        eprintln!("[live] --ts-a and --ts-b are for ISDB-T; use --ts with --system j83b");
        return 2;
    }
    let cfg = J83bLiveConfig { raw_queue: 256, symbol_queue: 512, pll_scale: a.pll, ts_out };
    let (live, mut feeder) = J83bLive::start(cfg);
    let t0 = Instant::now();
    let (cpu0, _, _) = process_usage();
    let (mut last_t, mut last_cpu, mut next_report) = (0f64, cpu0, 1.0f64);
    let mut max_cores = 0f64;
    let mut max_ws = 0usize;
    let mut report = |live: &J83bLive, force: bool| {
        let el = t0.elapsed().as_secs_f64();
        if !force && el < next_report {
            return;
        }
        next_report = el.floor() + 1.0;
        let (cpu, ws, _) = process_usage();
        let cores = (cpu - last_cpu) / (el - last_t).max(1e-9);
        (last_t, last_cpu) = (el, cpu);
        max_cores = max_cores.max(cores);
        max_ws = max_ws.max(ws);
        let s = live.stats.lock().unwrap().clone();
        eprintln!("[live] t={el:7.2}s {} overflow={} | cpu={cores:.2} ws={}MB", j83b_line(&s), live.overflow_chunks(), ws >> 20);
    };

    let mut device_error = None;
    if let Some(path) = &a.input {
        let f = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("[live] {path}: {e}");
                return 2;
            }
        };
        let mut r = std::io::BufReader::with_capacity(1 << 20, f);
        let mut blk = vec![0u8; 1024];
        while std::io::Read::read_exact(&mut r, &mut blk).is_ok() {
            feeder.push_wait(&blk);
            report(&live, false);
        }
    } else {
        let setup = tuner_setup(&a);
        let dev = match Device::open(&SDRPLAY_INTERFACE_GUID, a.index) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("[live] open failed: {e}");
                return 3;
            }
        };
        if a.high_priority {
            use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
        }
        eprintln!("[live] {} system=j83b freq={} gain={} pll={} priority={} transfer={:?}", dev.path, a.freq, a.gain, a.pll,
            if a.high_priority { "high" } else { "normal" }, a.transfer);
        let mut stats = CaptureStats::default();
        let mut first_block: Option<f64> = None;
        let r = capture_with(a.transfer, &dev, &setup, &CaptureLimits::default(), &mut stats, |blk, _| {
            if first_block.is_none() {
                first_block = Some(t0.elapsed().as_secs_f64());
            }
            feeder.push(blk);
            report(&live, false);
            t0.elapsed().as_secs_f64() < a.seconds
        });
        if let Err(e) = r {
            eprintln!("[live] capture stopped: {e}");
            device_error = Some(e);
        }
        eprintln!("[live] usb: transfers={} packets={} bad_packets={} odd_packets={} transfer_errors={} last_error=0x{:x} unwritten_blocks={} max_submit_gap_ms={:.1} first_block={:.3}s",
            stats.transfers, stats.packets, stats.bad_packets, stats.odd_packets, stats.transfer_errors, stats.last_error, stats.unwritten_blocks,
            stats.max_submit_gap_us as f64 / 1e3,
            first_block.unwrap_or(f64::NAN));
    }
    let wall_in = t0.elapsed().as_secs_f64();
    let overflow = live.overflow_chunks();
    let fin = live.finish(feeder);
    let wall = t0.elapsed().as_secs_f64();
    let (cpu, _, _) = process_usage();
    let f = fin.fec_total();
    eprintln!("[live] total: {}", j83b_line(&fin));
    eprintln!("[live] rs: clean={} corrected={} ({} symbols) uncorrectable={} control_word={:?} control_word_rejects={} conj={} orientation_flips={}{}",
        f.rs_clean, f.rs_corrected, f.rs_corrected_symbols, f.rs_uncorrectable, f.control_word, f.control_word_rejects, f.conj, f.orientation_flips,
        if fin.write_failed { " (TS write failed)" } else { "" });
    eprintln!("[live] done: input={wall_in:.2}s drain={:.2}s first_ts={:.3}s startup={} backward={} overflow_chunks={overflow} cpu_mean={:.2} cpu_max={max_cores:.2} ws_max={}MB",
        wall - wall_in, fin.first_ts_s.unwrap_or(f64::NAN), fin.startup_blocks, fin.backward, (cpu - cpu0) / wall.max(1e-9), max_ws >> 20);
    if device_error.is_some() { 3 } else { 0 }
}

enum OutMsg {
    Ready,
    Ts(Vec<u8>),
    Error(String),
    Done,
}

/// 再多重化の出力を標準出力のスレッドへ渡す。DriverHost の読み取りが遅れると send で待ち、
/// その遅れは処理系のキューを経て取り込みの欠落として検出される
struct ChannelWriter(std::sync::mpsc::SyncSender<OutMsg>);

impl Write for ChannelWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.send(OutMsg::Ts(b.to_vec())).map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))?;
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// serve の処理系 (系統ごと)
enum Pipe {
    Isdbt(msi2500_frontend::live::Live),
    J83b(msi2500_frontend::live_j83b::J83bLive),
}

impl Pipe {
    /// キューの残りを処理し終えるまで待ち、最終の統計の 1 行を返す
    /// overflow_chunks は生ブロックのキューが満杯で捨てたチャンクの数。lost と gaps には USB や機器の欠落と区別せずに含まれるため、
    /// 処理の遅れによる欠落を見分けられるよう別に出す。finish の残りの投入は待つため、finish の前に読んでも数は変わらない
    fn finish(self, feeder: msi2500_frontend::live::Feeder) -> String {
        match self {
            Pipe::Isdbt(live) => {
                let overflow = live.overflow_chunks();
                let fin = live.finish(feeder);
                let (fa, fb) = (fin.layer_total(0), fin.layer_total(1));
                format!("blocks={} lost={} gaps={} bridged={} overflow_chunks={overflow} erased_symbols={} backward={} segments={} B blk={} unc={} | A blk={} unc={} | remux frames={} packets={} late={} forced={}",
                    fin.blocks, fin.lost_samples, fin.gaps, fin.bridged, fin.ofdm.erased_symbols, fin.backward, fin.segments, fb.blocks, fb.uncorrectable, fa.blocks, fa.uncorrectable,
                    fin.remux.frames, fin.remux.packets, fin.remux.late, fin.remux.forced)
            }
            Pipe::J83b(live) => {
                let overflow = live.overflow_chunks();
                let fin = live.finish(feeder);
                format!("{} overflow_chunks={overflow} first_ts={:.3}s", j83b_line(&fin), fin.first_ts_s.unwrap_or(f64::NAN))
            }
        }
    }
}

// 実測で地デジの初回 TS は約 2 秒。生ブロックキュー (約 3.1 秒) の滞留も見込んで待つ。
const ISDBT_TS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

struct IsdbtTsWatchdog {
    reset: std::sync::Arc<std::sync::atomic::AtomicBool>,
    last_progress: Option<Instant>,
}

impl IsdbtTsWatchdog {
    fn check(&mut self, now: Instant) {
        if self.last_progress.is_some_and(|last| now.duration_since(last) >= ISDBT_TS_TIMEOUT) {
            self.reset.store(true, std::sync::atomic::Ordering::Relaxed);
            self.last_progress = Some(now);
        }
    }
}

/// serve の出力。処理系からの OutMsg を hostproto のフレームで標準出力へ書き、250 ms ごとに状態フレームを出す。
/// 標準出力へ書けなくなったら stop を立てる。(終了コード, DriverHost が拒むため取り除いたパケット数) を返す。
/// mer は状態フレームの payload に載せる復調器の MER (dB、測れていなければ None)
fn serve_output(
    stdout: &mut impl Write,
    orx: std::sync::mpsc::Receiver<OutMsg>,
    stop: &std::sync::atomic::AtomicBool,
    rs_counts: &dyn Fn() -> (u64, u64),
    mer: &dyn Fn() -> Option<f32>,
    mut watchdog: Option<IsdbtTsWatchdog>,
) -> (i32, usize) {
    use msi2500_frontend::hostproto::{retain_valid_packets, status_payload, write_frame, Kind, MAX_TS};
    use std::sync::atomic::Ordering;
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Duration;

    // 品質は直近の状態フレームからの B 階層の RS の成功割合 (0〜10000)。RF の C/N ではない
    let mut code = 0;
    let mut out_ok = true;
    let (mut quality, mut last_acc, mut last_rej) = (0u32, 0u64, 0u64);
    let mut last_status = Instant::now();
    let mut last_ts: Option<Instant> = None;
    let mut dropped = 0usize;
    loop {
        let m = orx.recv_timeout(Duration::from_millis(250));
        let mut write = |kind: Kind, payload: &[u8], quality: u32, acc: u64, rej: u64| {
            if out_ok && write_frame(&mut *stdout, kind, payload, quality, acc, rej).and_then(|_| stdout.flush()).is_err() {
                // DriverHost が読み取りを止めた。受信を止め、残りを読み捨てて終わる
                out_ok = false;
                stop.store(true, Ordering::Relaxed);
            }
        };
        let (acc, rej) = rs_counts();
        match m {
            Ok(OutMsg::Ready) => {
                write(Kind::Ready, &[], 0, acc, rej);
                if let Some(watchdog) = &mut watchdog {
                    watchdog.last_progress = Some(Instant::now());
                }
            }
            Ok(OutMsg::Ts(mut ts)) => {
                dropped += retain_valid_packets(&mut ts);
                // DriverHost は TS のフレームの品質で信号レベルを更新し、BonDriver の利用側は最初の TS の時点で
                // 信号レベルが 0 でないことを期待する。状態フレームの値はまだ 0 の場合があるため、
                // 直近の状態フレーム以降の RS の結果 (なければ累計) から求める
                let (da, dr) = (acc - last_acc.min(acc), rej - last_rej.min(rej));
                let q = if da + dr > 0 {
                    (da * 10_000 / (da + dr)) as u32
                } else if acc + rej > 0 {
                    (acc * 10_000 / (acc + rej)) as u32
                } else {
                    quality
                };
                // DriverHost は MER の報告がない間は品質 (RS の成功割合) を C/N として返すため、
                // 最初の TS の前に MER を載せた状態を送り、受信開始の時点から MER を表示させる
                if last_ts.is_none() && !ts.is_empty() {
                    write(Kind::Status, &status_payload(mer()), q, acc, rej);
                }
                for chunk in ts.chunks(MAX_TS) {
                    write(Kind::Ts, chunk, q, acc, rej);
                }
                if !ts.is_empty() {
                    last_ts = Some(Instant::now());
                    if let Some(watchdog) = &mut watchdog {
                        watchdog.last_progress = last_ts;
                    }
                }
            }
            Ok(OutMsg::Error(e)) => {
                eprintln!("[serve] {e}");
                write(Kind::Error, e.as_bytes(), 0, acc, rej);
                code = 1;
                stop.store(true, Ordering::Relaxed);
            }
            Ok(OutMsg::Done) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if !stop.load(Ordering::Relaxed) {
            if let Some(watchdog) = &mut watchdog {
                watchdog.check(Instant::now());
            }
        }
        if last_status.elapsed() >= Duration::from_millis(250) {
            let (da, dr) = (acc - last_acc.min(acc), rej - last_rej.min(rej));
            quality = if last_ts.is_some_and(|t| t.elapsed() < Duration::from_secs(3)) && da + dr > 0 {
                (da * 10_000 / (da + dr)) as u32
            } else {
                0
            };
            (last_acc, last_rej) = (acc, rej);
            write(Kind::Status, &status_payload(mer()), quality, acc, rej);
            last_status = Instant::now();
        }
    }
    (code, dropped)
}

/// serve と ops の引数。(受信の設定, --path, --stdin)
fn parse_serve(mut it: impl Iterator<Item = String>) -> Result<(Args, Option<String>, bool), String> {
    let mut a = Args {
        seconds: f64::INFINITY, out: None, freq: 0, gain: 40, bw: 6_000_000, front_end: FrontEnd::Default, index: 0,
        input: None, ts_a: None, ts_b: None, ts_mux: None,
        viterbi_threads: std::thread::available_parallelism().map(|n| n.get().min(4)).unwrap_or(2),
        high_priority: false,
        transfer: Transfer::Isoch,
        j83b: false,
        pll: 1.0,
    };
    let mut path: Option<String> = None;
    let mut stdin = false;
    let parsed: Result<(), String> = (|| {
        while let Some(k) = it.next() {
            if k == "--stdin" {
                stdin = true;
                continue;
            }
            let v = it.next().ok_or(format!("{k} needs a value"))?;
            match k.as_str() {
                "--path" => path = Some(v),
                "--system" => a.j83b = parse_system(&v)?,
                "--pll" => a.pll = v.parse().map_err(|e| format!("--pll: {e}"))?,
                "--index" => a.index = v.parse().map_err(|e| format!("--index: {e}"))?,
                "--frequency" => a.freq = v.parse().map_err(|e| format!("--frequency: {e}"))?,
                "--gain" => a.gain = v.parse().map_err(|e| format!("--gain: {e}"))?,
                "--viterbi-threads" => a.viterbi_threads = v.parse().map_err(|e| format!("--viterbi-threads: {e}"))?,
                "--transfer" => a.transfer = parse_transfer(&v)?,
                x => return Err(format!("unknown argument {x}")),
            }
        }
        if a.j83b {
            if !J83B_RANGE.contains(&a.freq) {
                return Err("--frequency must be in 90..775 MHz for --system j83b".into());
            }
        } else if !(470_000_000..=770_000_000).contains(&a.freq) {
            return Err("--frequency must be a UHF channel centre in Hz".into());
        }
        if !(0.1..=20.0).contains(&a.pll) {
            return Err("--pll must be 0.1..20".into());
        }
        if !(0..=102).contains(&a.gain) {
            return Err("--gain must be 0..102".into());
        }
        if stdin && path.is_some() {
            return Err("--stdin and --path cannot be combined".into());
        }
        Ok(())
    })();
    parsed.map(|_| (a, path, stdin))
}

/// px4-cused が送る制御転送の列を出す (ops)。WinUSB 版の取り込み (usb.rs の capture) と同じく、
/// setup の列の後に alternate 1 へ切り替えて転送を投入し、開始要求 (0x43) を送る。停止では転送を止め、
/// 20 ms あけて停止要求 (0x45) を送ってから stop の列 (ADC の休止) を送る。
/// レジスターの計算を Linux のデーモンへ書き写さず、WinUSB 版と同じ計算を使うために helper が出す
fn run_ops(it: impl Iterator<Item = String>) -> i32 {
    use msi2500_frontend::regs::{adc_stop, write_setup, Op};
    let a = match parse_serve(it) {
        Ok((a, None, false)) => a,
        Ok(_) => {
            eprintln!("[ops] --path and --stdin are not used");
            return 2;
        }
        Err(e) => {
            eprintln!("[ops] {e}");
            return 2;
        }
    };
    let line = |stage: &str, op: &Op| match *op {
        Op::Write(r, v) => {
            let (value, index) = write_setup(r, v);
            format!("{stage} 41 {value:04x} {index:04x}\n")
        }
        Op::Stop => format!("{stage} 45 0000 0000\n"),
        Op::Start => format!("{stage} 43 0000 0000\n"),
    };
    let mut out = String::new();
    for op in tuner_setup(&a).iter() {
        out += &line("setup", op);
    }
    for op in adc_stop().iter() {
        out += &line("stop", op);
    }
    let mut stdout = std::io::stdout().lock();
    if stdout.write_all(out.as_bytes()).and_then(|_| stdout.flush()).is_err() {
        return 1;
    }
    0
}

/// DriverHost_PX4 (--path) と px4-cused (--stdin) から起動される受信。標準出力へ hostproto の形式で TS と状態を出す。
/// --path では標準入力の終わり (または 1 バイト) を、--stdin では生ブロックの入力の終わりを停止要求として扱う。
/// 終了コード: 0 正常、1 失敗、2 引数の誤り。
fn run_serve(it: impl Iterator<Item = String>) -> i32 {
    use msi2500_frontend::hostproto::{write_frame, Kind};
    use msi2500_frontend::live::{Live, LiveConfig};
    use msi2500_frontend::live_j83b::{J83bLive, J83bLiveConfig};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::sync_channel;
    use std::sync::Arc;

    let parsed = parse_serve(it).and_then(|(a, path, stdin)| {
        if cfg!(not(windows)) && !stdin {
            Err("serve needs --stdin on this platform (px4-cused owns the USB device)".to_string())
        } else {
            Ok((a, path, stdin))
        }
    });
    let mut stdout = std::io::stdout().lock();
    let (a, path, use_stdin) = match parsed {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[serve] {e}");
            let _ = write_frame(&mut stdout, Kind::Error, e.as_bytes(), 0, 0, 0).and_then(|_| stdout.flush());
            return 2;
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    if !use_stdin {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut b = [0u8; 1];
            let _ = std::io::Read::read(&mut std::io::stdin(), &mut b);
            eprintln!("[serve] stop requested via stdin");
            stop.store(true, Ordering::Relaxed);
        });
    }
    let (otx, orx) = sync_channel::<OutMsg>(256);
    // 品質の元になる RS の成功数と失敗数 (ISDB-T は B 階層、J.83B は全 RS ブロック)
    // MER は ISDB-T は B 階層、J.83B は判定帰還中の復調器の値
    type MerFn = Box<dyn Fn() -> Option<f32>>;
    let watchdog = (!a.j83b).then(|| IsdbtTsWatchdog {
        reset: Arc::new(AtomicBool::new(false)),
        last_progress: None,
    });
    let (pipe, mut feeder, rs_counts, mer): (Pipe, _, Box<dyn Fn() -> (u64, u64)>, MerFn) = if a.j83b {
        let cfg = J83bLiveConfig { raw_queue: 256, symbol_queue: 512, pll_scale: a.pll, ts_out: Some(Box::new(ChannelWriter(otx.clone()))) };
        let (live, feeder) = J83bLive::start(cfg);
        let st = live.stats.clone();
        let counts = move || {
            let f = st.lock().unwrap().fec_total();
            (f.rs_clean + f.rs_corrected, f.rs_uncorrectable)
        };
        let st = live.stats.clone();
        let mer = move || {
            let q = &st.lock().unwrap().qam;
            q.dd.then_some(q.mer_db)
        };
        (Pipe::J83b(live), feeder, Box::new(counts), Box::new(mer))
    } else {
        let cfg = LiveConfig {
            viterbi_threads: a.viterbi_threads.max(1),
            raw_queue: 256,
            symbol_queue: 512,
            ts_out: [None, None],
            ts_mux: Some(Box::new(ChannelWriter(otx.clone()))),
        };
        let reset = watchdog.as_ref().map(|watchdog| watchdog.reset.clone());
        let (live, feeder) = Live::start_with_reset(cfg, reset);
        let st = live.stats.clone();
        let counts = move || {
            let b = st.lock().unwrap().layer_total(1);
            (b.clean + b.corrected, b.uncorrectable)
        };
        let st = live.stats.clone();
        let mer = move || {
            let o = &st.lock().unwrap().ofdm;
            (o.acquired && o.mer_db[1] != 0.0).then_some(o.mer_db[1])
        };
        (Pipe::Isdbt(live), feeder, Box::new(counts), Box::new(mer))
    };
    let capture_thread = {
        let otx = otx.clone();
        let stop = stop.clone();
        std::thread::Builder::new().name("capture".into()).spawn(move || {
            if use_stdin {
                eprintln!("[serve] stdin system={} freq={} gain={} viterbi_threads={}", if a.j83b { "j83b" } else { "isdbt" },
                    a.freq, a.gain, a.viterbi_threads);
                let mut ready = false;
                let (blocks, r) = read_stdin_blocks(&stop, |blk| {
                    if !ready {
                        ready = true;
                        let _ = otx.send(OutMsg::Ready);
                    }
                    feeder.push(blk);
                });
                eprintln!("[serve] stdin: blocks={blocks}");
                eprintln!("[serve] done: {}", pipe.finish(feeder));
                let _ = otx.send(match r {
                    Err(e) if !stop.load(Ordering::Relaxed) => OutMsg::Error(e),
                    _ => OutMsg::Done,
                });
                return;
            }
            #[cfg(not(windows))]
            {
                let _ = path;
                let _ = otx.send(OutMsg::Error("no capture source".into()));
                pipe.finish(feeder);
            }
            #[cfg(windows)]
            {
            let setup = tuner_setup(&a);
            let dev = match path {
                Some(p) => Device::open_path(p),
                None => Device::open(&SDRPLAY_INTERFACE_GUID, a.index),
            };
            let dev = match dev {
                Ok(d) => d,
                Err(e) => {
                    let _ = otx.send(OutMsg::Error(format!("open failed: {e}")));
                    pipe.finish(feeder);
                    return;
                }
            };
            eprintln!("[serve] {} system={} freq={} gain={} viterbi_threads={}", dev.path, if a.j83b { "j83b" } else { "isdbt" },
                a.freq, a.gain, a.viterbi_threads);
            let mut cs = CaptureStats::default();
            let mut ready = false;
            let r = capture_with(a.transfer, &dev, &setup, &CaptureLimits::default(), &mut cs, |blk, _| {
                if !ready {
                    ready = true;
                    let _ = otx.send(OutMsg::Ready);
                }
                feeder.push(blk);
                !stop.load(Ordering::Relaxed)
            });
            eprintln!("[serve] usb: transfers={} packets={} bad_packets={} odd_packets={} transfer_errors={} last_error=0x{:x} unwritten_blocks={} max_submit_gap_ms={:.1}",
                cs.transfers, cs.packets, cs.bad_packets, cs.odd_packets, cs.transfer_errors, cs.last_error, cs.unwritten_blocks,
                cs.max_submit_gap_us as f64 / 1e3);
            eprintln!("[serve] done: {}", pipe.finish(feeder));
            let _ = otx.send(match r {
                Err(e) if !stop.load(Ordering::Relaxed) => OutMsg::Error(format!("capture stopped: {e}")),
                _ => OutMsg::Done,
            });
            }
        }).expect("spawn capture thread")
    };
    drop(otx);

    let (code, dropped) = serve_output(&mut stdout, orx, &stop, rs_counts.as_ref(), mer.as_ref(), watchdog);
    let _ = capture_thread.join();
    if dropped > 0 {
        eprintln!("[serve] dropped {dropped} packets that DriverHost would reject (TEI or invalid adaptation field)");
    }
    code
}

/// 標準入力から生ブロック (1024 バイト) を読み、on_block へ渡す。入力の終わりは停止要求として扱い、
/// ブロックの途中で終わった端数は捨てる。(読んだブロック数, 読み取りの失敗) を返す。
/// 処理系のキューが満杯でも読み取りは止めない (Feeder::push がチャンクを捨て、OFDM がブロック番号の欠落として扱う)。
/// px4-cused の USB の受信を待たせると、MSi2500 の FIFO があふれて欠落の位置が分からなくなるため
fn read_stdin_blocks(stop: &std::sync::atomic::AtomicBool, mut on_block: impl FnMut(&[u8])) -> (u64, Result<(), String>) {
    use msi2500_frontend::live::CHUNK_BLOCKS;
    use std::io::Read;
    use std::sync::atomic::Ordering;
    const BLOCK: usize = 1024;
    let mut stdin = std::io::BufReader::with_capacity(CHUNK_BLOCKS * BLOCK, std::io::stdin().lock());
    let mut blk = [0u8; BLOCK];
    let mut blocks = 0u64;
    while !stop.load(Ordering::Relaxed) {
        if let Err(e) = stdin.read_exact(&mut blk) {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                eprintln!("[serve] stop requested by the end of stdin");
                return (blocks, Ok(()));
            }
            return (blocks, Err(format!("stdin read failed: {e}")));
        }
        blocks += 1;
        on_block(&blk);
    }
    (blocks, Ok(()))
}

/// DriverHost_PX4 の PX-S1UD の実装から起動される J.83B の復調。標準入力で s1ud.rs のブロック
/// (Siano の型 0x037C のメッセージ本体 14724 バイト) を受け、標準出力へ serve と同じ形式で TS と状態を出す。
/// USB は DriverHost が持つため、この helper は機器を開かない。標準入力の終わりで残りを処理して終わる。
/// 終了コード: 0 正常、1 失敗、2 引数の誤り。
fn run_serve_s1ud(mut it: impl Iterator<Item = String>) -> i32 {
    use msi2500_frontend::hostproto::{write_frame, Kind};
    use msi2500_frontend::live_j83b::{J83bLive, J83bLiveConfig};
    use msi2500_frontend::s1ud::BLOCK_BYTES;
    use std::io::Read;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::mpsc::{sync_channel, TrySendError};
    use std::sync::Arc;

    // 1 チャンクは 16 ブロック (約 10 ms)。キューは 256 チャンク (約 2.5 秒) で、
    // 起動直後の FFT の計画や長い欠落をつなぐ試行 (1 ブロックに数十 ms) を吸収する
    const CHUNK_BLOCKS: usize = 16;
    let mut pll = 1.0f32;
    let mut j83c_levels: Option<u32> = None;
    let parsed: Result<(), String> = (|| {
        while let Some(k) = it.next() {
            let v = it.next().ok_or(format!("{k} needs a value"))?;
            match k.as_str() {
                "--pll" => pll = v.parse().map_err(|e| format!("--pll: {e}"))?,
                "--system" => {
                    j83c_levels = match v.as_str() {
                        "j83b" => None,
                        "j83c64" => Some(8),
                        "j83c256" => Some(16),
                        x => return Err(format!("unknown --system {x} (j83b, j83c64 or j83c256)")),
                    }
                }
                x => return Err(format!("unknown argument {x}")),
            }
        }
        if !(0.1..=20.0).contains(&pll) {
            return Err("--pll must be 0.1..20".into());
        }
        Ok(())
    })();
    let mut stdout = std::io::stdout().lock();
    if let Err(e) = parsed {
        eprintln!("[serve-s1ud] {e}");
        let _ = write_frame(&mut stdout, Kind::Error, e.as_bytes(), 0, 0, 0).and_then(|_| stdout.flush());
        return 2;
    }

    let stop = Arc::new(AtomicBool::new(false));
    let (otx, orx) = sync_channel::<OutMsg>(256);
    let cfg = J83bLiveConfig { raw_queue: 256, symbol_queue: 512, pll_scale: pll, ts_out: Some(Box::new(ChannelWriter(otx.clone()))) };
    let (live, raw_tx) = J83bLive::start_s1ud_with(cfg, j83c_levels);
    let st = live.stats.clone();
    let rs_counts = move || {
        let f = st.lock().unwrap().fec_total();
        (f.rs_clean + f.rs_corrected, f.rs_uncorrectable)
    };
    // MER は判定帰還で追従している間だけ渡す。CMA で収束を待つ間の値は C/N の目安にならない
    let st = live.stats.clone();
    let mer = move || {
        let q = &st.lock().unwrap().qam;
        q.dd.then_some(q.mer_db)
    };
    let input_thread = {
        let otx = otx.clone();
        let stop = stop.clone();
        std::thread::Builder::new().name("stdin".into()).spawn(move || {
            let mut stdin = std::io::stdin().lock();
            let (mut ready, mut blocks) = (false, 0u64);
            let dropped = AtomicU64::new(0);
            let mut chunk = Vec::with_capacity(CHUNK_BLOCKS * BLOCK_BYTES);
            let mut blk = vec![0u8; BLOCK_BYTES];
            let mut error = None;
            // 復調の開発用に、受けたブロックをそのままファイルへ書き出す (examples の入力と同じ形式)。
            // DriverHost の INI では指定できないため、環境変数で指定し、既存のファイルは上書きしない。
            // 書き込みに失敗したら以降は書かず、受信そのものは続ける
            let mut dump = std::env::var_os("MSI2500_S1UD_DUMP").and_then(|path| {
                match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                    Ok(f) => Some(std::io::BufWriter::with_capacity(1 << 20, f)),
                    Err(e) => {
                        eprintln!("[serve-s1ud] dump open failed: {e}");
                        None
                    }
                }
            });
            while !stop.load(Ordering::Relaxed) {
                if let Err(e) = stdin.read_exact(&mut blk) {
                    // 標準入力の終わりは停止要求 (ブロックの途中で終わった端数は捨てる)
                    if e.kind() != std::io::ErrorKind::UnexpectedEof {
                        error = Some(format!("stdin read failed: {e}"));
                    }
                    break;
                }
                if let Some(f) = dump.as_mut() {
                    if let Err(e) = f.write_all(&blk) {
                        eprintln!("[serve-s1ud] dump write failed: {e}");
                        dump = None;
                    }
                }
                if !ready {
                    ready = true;
                    let _ = otx.send(OutMsg::Ready);
                }
                blocks += 1;
                chunk.extend_from_slice(&blk);
                if chunk.len() >= CHUNK_BLOCKS * BLOCK_BYTES {
                    let full = std::mem::replace(&mut chunk, Vec::with_capacity(CHUNK_BLOCKS * BLOCK_BYTES));
                    // 復調が遅れても標準入力の読み取りは止めない。DriverHost の USB の受信を待たせると、
                    // チップ側でブロックが落ちて区別できなくなるため、ここで捨てる。捨てたブロックは
                    // ブロック番号の欠落として S1udFrontend が検出する
                    match raw_tx.try_send(full) {
                        Ok(()) => {}
                        Err(TrySendError::Full(_)) => {
                            dropped.fetch_add(CHUNK_BLOCKS as u64, Ordering::Relaxed);
                        }
                        Err(TrySendError::Disconnected(_)) => break,
                    }
                }
            }
            if !chunk.is_empty() {
                let _ = raw_tx.send(chunk);
            }
            drop(raw_tx);
            let fin = live.join();
            eprintln!("[serve-s1ud] done: input_blocks={blocks} queue_dropped_blocks={} {} first_ts={:.3}s",
                dropped.load(Ordering::Relaxed), j83b_line(&fin), fin.first_ts_s.unwrap_or(f64::NAN));
            let _ = otx.send(match error {
                Some(e) => OutMsg::Error(e),
                None => OutMsg::Done,
            });
        }).expect("spawn stdin thread")
    };
    drop(otx);
    let (code, dropped) = serve_output(&mut stdout, orx, &stop, &rs_counts, &mer, None);
    let _ = input_thread.join();
    if dropped > 0 {
        eprintln!("[serve-s1ud] dropped {dropped} packets that DriverHost would reject (TEI or invalid adaptation field)");
    }
    code
}

fn main() {
    let mut args = std::env::args().skip(1);
    let code = match args.next().as_deref() {
        Some("demod") => match args.next() {
            Some(p) => {
                let ts = args.next();
                run_demod(&p, ts.as_deref())
            }
            None => {
                eprintln!("usage: msi2500_frontend demod RAW_BLOCKS_FILE [TS_OUT_B]");
                2
            }
        },
        #[cfg(windows)]
        Some("capture") => match parse(args) {
            Ok(a) => run_capture(a),
            Err(e) => {
                eprintln!("{e}");
                2
            }
        },
        Some("serve") => run_serve(args),
        Some("ops") => run_ops(args),
        Some("serve-s1ud") => run_serve_s1ud(args),
        #[cfg(windows)]
        Some("live") => match parse(args) {
            Ok(a) if a.j83b => run_live_j83b(a),
            Ok(a) => run_live(a),
            Err(e) => {
                eprintln!("{e}");
                2
            }
        },
        _ => {
            eprintln!("usage: msi2500_frontend capture [--seconds N] [--out PATH|-] [--freq HZ|--channel N] [--gain DB] [--bw HZ] [--frontend default|sdrplay] [--index N] [--transfer isoch|bulk]");
            eprintln!("       msi2500_frontend live [--seconds N] [--freq HZ|--channel N] [--gain DB] [--index N] [--input RAW_BLOCKS_FILE] [--ts PATH] [--ts-a PATH] [--ts-b PATH] [--viterbi-threads N] [--priority normal|high] [--transfer isoch|bulk]");
            eprintln!("       msi2500_frontend live --system j83b [--seconds N] [--freq HZ|--hch N] [--gain DB] [--index N] [--input RAW_BLOCKS_FILE] [--ts PATH] [--pll X] [--priority normal|high]");
            eprintln!("       msi2500_frontend serve --path DEVICE_PATH|--index N --frequency HZ [--system isdbt|j83b] [--gain DB] [--viterbi-threads N] [--pll X]");
            eprintln!("       msi2500_frontend serve --stdin --frequency HZ [--system isdbt|j83b] [--gain DB] [--viterbi-threads N] [--pll X]");
            eprintln!("       msi2500_frontend ops --frequency HZ [--system isdbt|j83b] [--gain DB]");
            eprintln!("       msi2500_frontend serve-s1ud [--pll X] [--system j83b|j83c64|j83c256]  (PX-S1UD IQ blocks on stdin)");
            eprintln!("       msi2500_frontend demod RAW_BLOCKS_FILE [TS_OUT_B]");
            2
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn isdbt_watchdog_waits_for_input_and_limits_resync_frequency() {
        let reset = Arc::new(AtomicBool::new(false));
        let mut watchdog = IsdbtTsWatchdog { reset: reset.clone(), last_progress: None };
        let start = Instant::now();
        watchdog.check(start);
        assert!(!reset.load(Ordering::Relaxed));

        watchdog.last_progress = Some(start);
        let deadline = start + ISDBT_TS_TIMEOUT;
        watchdog.check(deadline - Duration::from_millis(1));
        assert!(!reset.load(Ordering::Relaxed));
        watchdog.check(deadline);
        assert!(reset.swap(false, Ordering::Relaxed));
        watchdog.check(deadline + Duration::from_secs(1));
        assert!(!reset.load(Ordering::Relaxed));

        let resumed = deadline + Duration::from_secs(5);
        watchdog.last_progress = Some(resumed);
        watchdog.check(deadline + ISDBT_TS_TIMEOUT);
        assert!(!reset.load(Ordering::Relaxed));
        watchdog.check(resumed + ISDBT_TS_TIMEOUT);
        assert!(reset.load(Ordering::Relaxed));
    }
}
