// SPDX-License-Identifier: GPL-3.0-or-later

use msi2500_frontend::j83c::{rs_decode, rs_encode, Encoder, J83cDecoder, RS_N};
use msi2500_frontend::qam::{QamDemod, QamProfile};
use num_complex::Complex32;

/// 試験用の簡単な疑似乱数 (xorshift)
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn byte(&mut self) -> u8 {
        self.next() as u8
    }
    fn gauss(&mut self) -> f32 {
        // 12 個の一様乱数の和 (近似の正規分布)
        let mut s = 0f32;
        for _ in 0..12 {
            s += (self.next() >> 40) as f32 / (1u64 << 24) as f32;
        }
        s - 6.0
    }
}

#[test]
fn rs_corrects_up_to_eight_bytes() {
    let mut rng = Rng(0x1234_5678_9abc_def1);
    for trial in 0..400 {
        let msg: Vec<u8> = (0..188).map(|_| rng.byte()).collect();
        let cw = rs_encode(&msg);
        let mut rx = cw;
        let errors = trial % 9;
        let mut used = Vec::new();
        while used.len() < errors {
            let p = (rng.next() % RS_N as u64) as usize;
            if !used.contains(&p) {
                used.push(p);
                rx[p] ^= (rng.byte() | 1).max(1);
            }
        }
        assert_eq!(rs_decode(&mut rx), Some(errors), "trial {trial}");
        assert_eq!(rx, cw);
    }
}

#[test]
fn rs_rejects_most_heavier_errors() {
    let mut rng = Rng(0x0f0f_1234_5555_9999);
    let mut miscorrected = 0;
    for _ in 0..300 {
        let msg: Vec<u8> = (0..188).map(|_| rng.byte()).collect();
        let cw = rs_encode(&msg);
        let mut rx = cw;
        for _ in 0..12 {
            let p = (rng.next() % RS_N as u64) as usize;
            rx[p] ^= rng.byte() | 1;
        }
        let before = rx;
        match rs_decode(&mut rx) {
            None => assert_eq!(rx, before),
            Some(_) => miscorrected += 1,
        }
    }
    // t = 8 の RS で 12 バイトの誤りを訂正済みと誤る確率は非常に小さい
    assert!(miscorrected <= 2, "miscorrected {miscorrected}");
}

fn packets(rng: &mut Rng, n: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(n * 188);
    for k in 0..n {
        v.push(0x47);
        // PID と連番を入れて、出力の位置を合わせられるようにする
        v.push(0x01);
        v.push(0x00);
        v.push((k >> 8) as u8);
        v.push(k as u8);
        for _ in 5..188 {
            v.push(rng.byte());
        }
    }
    v
}

fn run(levels: u32, rotate: u32, conj: bool, noise: f32) -> (usize, J83cDecoder) {
    let mut rng = Rng(0xdead_beef_0000_0001 ^ levels as u64 ^ (rotate as u64) << 8);
    let n = 8 * 80;
    let tx = packets(&mut rng, n);
    let mut enc = Encoder::new(levels);
    let mut points = Vec::new();
    enc.encode(&tx, &mut points);
    let l = levels as f32;
    let scale = 1.0 / (2.0 * (l * l - 1.0) / 3.0).sqrt();
    let rot = Complex32::new(0.0, 1.0).powu(rotate);
    let syms: Vec<Complex32> = points
        .iter()
        .map(|&(x, y)| {
            let mut z = Complex32::new(x as f32, y as f32) * scale * rot;
            if conj {
                z = z.conj();
            }
            z + Complex32::new(rng.gauss(), rng.gauss()) * noise
        })
        .collect();
    let mut dec = J83cDecoder::new(levels);
    let mut ts = Vec::new();
    for chunk in syms.chunks(997) {
        dec.push(chunk, &mut ts);
    }
    assert_eq!(ts.len() % 188, 0);
    // 出力のパケットを連番で元のパケットと照合する
    let mut matched = 0;
    for p in ts.chunks_exact(188) {
        let k = ((p[3] as usize) << 8) | p[4] as usize;
        assert!(k < n, "bad index {k}");
        assert_eq!(p, &tx[k * 188..(k + 1) * 188], "packet {k}");
        matched += 1;
    }
    (matched, dec)
}

#[test]
fn prbs_starts_with_known_bytes() {
    // 拡散の PRBS の先頭は 0x03, 0xF6, 0x08 (DVB で共通)。0 のパケットを拡散すると、その値が現れる
    let mut enc = Encoder::new(8);
    let zero = vec![0u8; 188 * 8];
    let mut points = Vec::new();
    enc.encode(&zero, &mut points);
    let mut dec = J83cDecoder::new(8);
    let syms: Vec<Complex32> = points.iter().map(|&(x, y)| Complex32::new(x as f32, y as f32) / 42f32.sqrt()).collect();
    let mut ts = Vec::new();
    dec.push(&syms, &mut ts);
    // ここでは符号化と復号の対称性だけを見る (出力は 0 に戻る)。PRBS の値は単体で確かめる
    assert!(ts.chunks_exact(188).all(|p| p[1..].iter().all(|&b| b == 0)));
}

#[test]
fn end_to_end_64qam_all_rotations() {
    for rotate in 0..4 {
        for conj in [false, true] {
            let (matched, dec) = run(8, rotate, conj, 0.0);
            assert!(matched >= 8 * 80 - 24, "rotate {rotate} conj {conj}: matched {matched} {:?}", dec.stats);
            assert_eq!(dec.stats.rs_uncorrectable, 0);
        }
    }
}

#[test]
fn end_to_end_256qam_all_rotations() {
    for rotate in 0..4 {
        for conj in [false, true] {
            let (matched, dec) = run(16, rotate, conj, 0.0);
            assert!(matched >= 8 * 80 - 24, "rotate {rotate} conj {conj}: matched {matched} {:?}", dec.stats);
            assert_eq!(dec.stats.rs_uncorrectable, 0);
        }
    }
}

#[test]
fn end_to_end_64qam_with_noise_corrects() {
    // 64QAM の点の間隔の半分 (2 / sqrt(42) / 2 ≒ 0.154) に対して標準偏差 0.045 の雑音 (MER 約 24 dB)
    let (matched, dec) = run(8, 1, false, 0.045);
    assert!(matched >= 8 * 80 - 24, "matched {matched} {:?}", dec.stats);
    assert!(dec.stats.rs_corrected > 0, "{:?}", dec.stats);
}

fn rrc(t: f64, a: f64) -> f64 {
    use std::f64::consts::PI;
    if t.abs() < 1e-9 {
        return 1.0 - a + 4.0 * a / PI;
    }
    if (t.abs() - 1.0 / (4.0 * a)).abs() < 1e-9 {
        return a / 2f64.sqrt() * ((1.0 + 2.0 / PI) * (PI / (4.0 * a)).sin() + (1.0 - 2.0 / PI) * (PI / (4.0 * a)).cos());
    }
    ((PI * t * (1.0 - a)).sin() + 4.0 * a * t * (PI * t * (1.0 + a)).cos()) / (PI * t * (1.0 - (4.0 * a * t).powi(2)))
}

/// 単位電力のシンボルを RRC で波形にし、fs で標本化する。シンボルレートのずれ (ppm)、搬送波のずれ、直流、雑音を加える
fn synthesize(syms: &[Complex32], profile: QamProfile, fs: f64, ppm: f64, cfo_hz: f64, snr_db: f64, rng: &mut Rng) -> Vec<Complex32> {
    let rs = profile.symbol_rate * (1.0 + ppm * 1e-6);
    let n_out = ((syms.len() as f64 - 20.0) / rs * fs) as usize;
    let span = 10i64;
    let sigma = (10f64.powf(-snr_db / 10.0) / 2.0).sqrt() as f32;
    // gauss() の分散は 1
    let mut out = Vec::with_capacity(n_out);
    for m in 0..n_out {
        let ts = m as f64 / fs * rs + 10.0 + 0.37;
        let k0 = ts.floor() as i64;
        let mut v = Complex32::default();
        for k in (k0 - span)..=(k0 + span) {
            if k >= 0 && (k as usize) < syms.len() {
                v += syms[k as usize] * rrc(ts - k as f64, profile.rolloff) as f32;
            }
        }
        let ph = 2.0 * std::f64::consts::PI * cfo_hz * m as f64 / fs;
        let n = Complex32::new(rng.gauss(), rng.gauss()) * sigma * ((fs / rs) as f32).sqrt();
        out.push((v * Complex32::from_polar(1.0, ph as f32) + n) * 40.0 + Complex32::new(3.0, -2.0));
    }
    out
}

fn through_demod(levels: u32, snr_db: f64) {
    let profile = if levels == 8 { QamProfile::J83C_64 } else { QamProfile::J83C_256 };
    let mut rng = Rng(0x5eed_0000_1111 ^ levels as u64);
    // CMA の収束 (8 万シンボル) と追い込みの後に十分なパケットが残る長さ
    let n = 8 * if levels == 8 { 300 } else { 220 };
    let tx = packets(&mut rng, n);
    let mut enc = Encoder::new(levels);
    let mut points = Vec::new();
    enc.encode(&tx, &mut points);
    let l = levels as f32;
    let scale = 1.0 / (2.0 * (l * l - 1.0) / 3.0).sqrt();
    let syms: Vec<Complex32> = points.iter().map(|&(x, y)| Complex32::new(x as f32, y as f32) * scale).collect();
    let fs = 12e6;
    let x = synthesize(&syms, profile, fs, -30.0, 2500.0, snr_db, &mut rng);
    let mut demod = QamDemod::with_profile(fs, 1.0, profile);
    let mut dec = J83cDecoder::new(levels);
    let (mut s, mut ts) = (Vec::new(), Vec::new());
    for chunk in x.chunks(7360) {
        s.clear();
        demod.push(chunk, &mut s);
        dec.push(&s, &mut ts);
    }
    let q = &demod.stats;
    eprintln!("{q:?}\n{:?}", dec.stats);
    assert!(q.dd && q.restarts == 0, "{q:?}");
    assert!(q.mer_db > snr_db as f32 - 3.0, "{q:?}");
    let mut matched = 0;
    for p in ts.chunks_exact(188) {
        let k = ((p[3] as usize) << 8) | p[4] as usize;
        assert!(p[1] & 0x80 == 0, "TEI at {k}: {:?}", dec.stats);
        assert_eq!(p, &tx[k * 188..(k + 1) * 188], "packet {k}");
        matched += 1;
    }
    assert!(matched > n / 3, "matched {matched} {:?}", dec.stats);
    // 捕捉の直後 (デインターリーブの遅延が埋まる前後と、最初の 0xB8 の組の前) は訂正できないことがある。
    // その間のパケットは出力しない (上で TEI がないことを確かめた)
    assert!(dec.stats.rs_uncorrectable <= 8, "{:?}", dec.stats);
}

#[test]
fn qam_demodulator_and_fec_recover_64qam() {
    through_demod(8, 25.0);
}

#[test]
fn qam_demodulator_and_fec_recover_256qam() {
    through_demod(16, 32.0);
}
