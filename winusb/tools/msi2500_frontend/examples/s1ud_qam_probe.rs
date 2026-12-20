// SPDX-License-Identifier: GPL-3.0-or-later

//! PX-S1UD の IQ のブロックの録音 (helper の MSI2500_S1UD_DUMP) を、指定した方式の QAM として復調し、
//! MER などを 0.5 秒ごとに出す。--ts を付けると J.83C の誤り訂正まで通して TS を書く。
//! 使い方: s1ud_qam_probe INPUT.blocks j83b|j83c64|j83c256 [シンボルレート Hz] [--ts OUT.ts]

use msi2500_frontend::j83c::J83cDecoder;
use msi2500_frontend::qam::QamProfile;
use msi2500_frontend::s1ud::{S1udFrontend, BLOCK_BYTES};
use std::env;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};

const SAMPLE_RATE: f64 = 12_000_000.0;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args: Vec<String> = env::args().skip(1).collect();
    let ts_path = match args.iter().position(|a| a == "--ts") {
        Some(i) if i + 1 < args.len() => {
            let p = args.remove(i + 1);
            args.remove(i);
            Some(p)
        }
        _ => None,
    };
    if args.len() < 2 {
        return Err("usage: s1ud_qam_probe INPUT.blocks j83b|j83c64|j83c256 [SYMBOL_RATE] [--ts OUT.ts]".into());
    }
    let mut profile = match args[1].as_str() {
        "j83b" => QamProfile::J83B,
        "j83c64" => QamProfile::J83C_64,
        "j83c256" => QamProfile::J83C_256,
        x => return Err(format!("unknown profile {x}").into()),
    };
    if let Some(sr) = args.get(2) {
        profile.symbol_rate = sr.parse()?;
    }
    // 誤り訂正は J.83C の方式でだけ行う (J.83B は live_j83b の経路で確かめる)
    if ts_path.is_some() && args[1] == "j83b" {
        return Err("--ts is for j83c64 and j83c256".into());
    }
    let mut fec = ts_path.as_ref().map(|_| J83cDecoder::new(profile.levels));
    let mut ts_out = match &ts_path {
        Some(p) => Some(BufWriter::new(File::create(p)?)),
        None => None,
    };
    let mut input = BufReader::new(File::open(&args[0])?);
    let mut front = S1udFrontend::with_profile(SAMPLE_RATE, 1.0, profile);
    let mut block = vec![0; BLOCK_BYTES];
    let mut symbols = Vec::new();
    let mut ts = Vec::new();
    let blocks_per_second = (SAMPLE_RATE / 7360.0) as u64;
    let mut n = 0u64;
    while input.read_exact(&mut block).is_ok() {
        symbols.clear();
        front.push_block(&block, &mut symbols);
        if let (Some(d), Some(w)) = (fec.as_mut(), ts_out.as_mut()) {
            ts.clear();
            d.push(&symbols, &mut ts);
            w.write_all(&ts)?;
        }
        n += 1;
        if n % (blocks_per_second / 2) == 0 {
            let q = front.demod_stats();
            print!(
                "t={:5.2}s dd={} mer={:5.1}dB restarts={} timing={:+.1}ppm carrier={:+.0}Hz out={}",
                n as f64 * 7360.0 / SAMPLE_RATE, q.dd, q.mer_db, q.restarts, q.timing_ppm, q.carrier_hz, q.output_symbols
            );
            match &fec {
                Some(d) => println!(" unc={} sync_losses={}", d.stats.rs_uncorrectable, d.stats.sync_losses),
                None => println!(),
            }
        }
    }
    println!("{:?}", front.stats);
    if let Some(d) = &fec {
        println!("{:?}", d.stats);
    }
    Ok(())
}
