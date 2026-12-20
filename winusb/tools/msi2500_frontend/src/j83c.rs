// SPDX-License-Identifier: GPL-3.0-or-later

//! J.83 Annex C (日本のケーブルテレビの ISDB-C とトランスモジュレーション) の誤り訂正。
//! 構成は J.83 Annex A (ETSI EN 300 429) と同じで、受信側は次の順に処理する。
//!
//! 1. 判定: 単位電力のシンボルを最寄りの点へ寄せ、象限から上位 2 ビット (Ik, Qk) を、象限 1 へ回転した点から
//!    下位のビットを得る。象限 2、3、4 の点は象限 1 の点を π/2、π、3π/2 回転したもの (EN 300 429 表 1)。
//! 2. 差動の復号: 上位 2 ビットは π/2 の回転に対して不変になるよう差動で符号化されている (8 節)。
//!    下位のビットは回転して配置されるため、受信した配置が 90 度単位で回っていても正しく戻る。
//!    スペクトルの反転 (共役) だけは区別できないため、両方の向きを並べて試す。
//! 3. バイトへの変換: 各シンボルの上位ビットからバイトの上位ビットへ詰める (8 節、図 5)。
//! 4. 同期: インターリーブ後も同期バイト (0x47、8 パケットごとに 0xB8) は 204 バイトごとに現れる。
//!    ビット単位で 204 バイト間隔の同期バイトを探してバイトの境界を決める。
//! 5. デインターリーブ: I = 12、M = 17 の畳み込みインターリーブ (7.3 節)。同期バイトは遅延 0 の枝を通る。
//! 6. RS(204,188) の復号: RS(255,239)、t = 8 の短縮符号。生成多項式の根は λ^0〜λ^15 (λ = 0x02)、
//!    体の多項式は x^8 + x^4 + x^3 + x^2 + 1 (7.2 節)。
//! 7. エネルギー拡散の解除: 1 + X^14 + X^15 の PRBS を 0xB8 のパケットごとに "100101010000000" で始め、
//!    同期バイトの間も進めるが同期バイトには掛けない (7.1 節)。0xB8 は 0x47 へ戻す。

use num_complex::Complex32;

/// RS 符号の長さと情報の長さ
pub const RS_N: usize = 204;
pub const RS_K: usize = 188;
const RS_T: usize = 8;
/// 畳み込みインターリーブの枝の数と、枝ごとの FIFO の深さの単位
pub const INTERLEAVE_I: usize = 12;
pub const INTERLEAVE_M: usize = 17;
/// 送信と受信のインターリーブを合わせた遅延 (バイト)。204 の倍数のため、パケットの境界は保たれる
const INTERLEAVE_DELAY: usize = (INTERLEAVE_I - 1) * INTERLEAVE_M * INTERLEAVE_I;

// ---------------------------------------------------------------- GF(256)

struct Gf256 {
    exp: [u8; 512],
    log: [u8; 256],
}

fn gf() -> &'static Gf256 {
    static GF: std::sync::OnceLock<Gf256> = std::sync::OnceLock::new();
    GF.get_or_init(|| {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x: u16 = 1;
        for i in 0..255 {
            exp[i] = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if x & 0x100 != 0 {
                x ^= 0x11d;
            }
        }
        for i in 255..512 {
            exp[i] = exp[i - 255];
        }
        Gf256 { exp, log }
    })
}

impl Gf256 {
    #[inline]
    fn mul(&self, a: u8, b: u8) -> u8 {
        if a == 0 || b == 0 {
            0
        } else {
            self.exp[self.log[a as usize] as usize + self.log[b as usize] as usize]
        }
    }
    #[inline]
    fn div(&self, a: u8, b: u8) -> u8 {
        if a == 0 {
            0
        } else {
            self.exp[self.log[a as usize] as usize + 255 - self.log[b as usize] as usize]
        }
    }
    #[inline]
    fn alpha(&self, e: usize) -> u8 {
        self.exp[e % 255]
    }
}

/// RS(204,188) の符号化。msg は 188 バイト、戻り値は 204 バイト (msg と 16 バイトのパリティ)
pub fn rs_encode(msg: &[u8]) -> [u8; RS_N] {
    let g = gf();
    // 生成多項式 (x + λ^0)...(x + λ^15) の係数 (gen[0] が最高次)
    let mut gen = vec![1u8];
    for i in 0..2 * RS_T {
        let root = g.alpha(i);
        let mut next = vec![0u8; gen.len() + 1];
        for (j, &c) in gen.iter().enumerate() {
            next[j] ^= c;
            next[j + 1] ^= g.mul(c, root);
        }
        gen = next;
    }
    let mut rem = [0u8; 2 * RS_T];
    for &m in &msg[..RS_K] {
        let f = m ^ rem[0];
        rem.copy_within(1.., 0);
        rem[2 * RS_T - 1] = 0;
        if f != 0 {
            for j in 0..2 * RS_T {
                rem[j] ^= g.mul(f, gen[j + 1]);
            }
        }
    }
    let mut out = [0u8; RS_N];
    out[..RS_K].copy_from_slice(&msg[..RS_K]);
    out[RS_K..].copy_from_slice(&rem);
    out
}

/// RS(204,188) の復号。訂正したバイト数を返し、訂正できないときは None (block は変えない)
pub fn rs_decode(block: &mut [u8; RS_N]) -> Option<usize> {
    let g = gf();
    // 先頭のバイトが最高次 (x^203) の係数
    let mut s = [0u8; 2 * RS_T];
    let mut any = false;
    for (j, sj) in s.iter_mut().enumerate() {
        let a = g.alpha(j);
        let mut acc = 0u8;
        for &b in block.iter() {
            acc = g.mul(acc, a) ^ b;
        }
        *sj = acc;
        any |= acc != 0;
    }
    if !any {
        return Some(0);
    }
    // Berlekamp-Massey
    let mut lambda = [0u8; 2 * RS_T + 1];
    let mut prev = [0u8; 2 * RS_T + 1];
    lambda[0] = 1;
    prev[0] = 1;
    let (mut l, mut m, mut b) = (0usize, 1usize, 1u8);
    for n in 0..2 * RS_T {
        let mut d = s[n];
        for i in 1..=l {
            d ^= g.mul(lambda[i], s[n - i]);
        }
        if d == 0 {
            m += 1;
            continue;
        }
        let coef = g.div(d, b);
        let t = lambda;
        for i in 0..=2 * RS_T - m {
            lambda[i + m] ^= g.mul(coef, prev[i]);
        }
        if 2 * l <= n {
            l = n + 1 - l;
            prev = t;
            b = d;
            m = 1;
        } else {
            m += 1;
        }
    }
    if l > RS_T {
        return None;
    }
    // Ω(x) = S(x) Λ(x) mod x^16
    let mut omega = [0u8; 2 * RS_T];
    for i in 0..2 * RS_T {
        let mut acc = 0u8;
        for j in 0..=i.min(l) {
            acc ^= g.mul(lambda[j], s[i - j]);
        }
        omega[i] = acc;
    }
    // Chien の探索。位置 p (次数) の誤りは X = α^p、Λ(X^-1) = 0
    let mut fixes = [(0usize, 0u8); RS_T];
    let mut found = 0;
    for p in 0..RS_N {
        let xinv = g.alpha(255 - p % 255);
        let mut v = 0u8;
        let mut xp = 1u8;
        for &c in lambda.iter().take(l + 1) {
            v ^= g.mul(c, xp);
            xp = g.mul(xp, xinv);
        }
        if v != 0 {
            continue;
        }
        if found == RS_T {
            return None;
        }
        // Forney (最初の根の指数 b = 0): e = X^(1-b) Ω(X^-1) / Λ'(X^-1)
        let mut om = 0u8;
        let mut xp = 1u8;
        for &c in omega.iter() {
            om ^= g.mul(c, xp);
            xp = g.mul(xp, xinv);
        }
        let mut dl = 0u8;
        let mut xp = 1u8;
        // Λ'(x) は奇数次の項だけが残る (標数 2)
        for i in (1..=l).step_by(2) {
            dl ^= g.mul(lambda[i], xp);
            xp = g.mul(xp, g.mul(xinv, xinv));
        }
        if dl == 0 {
            return None;
        }
        let e = g.mul(g.alpha(p), g.div(om, dl));
        fixes[found] = (RS_N - 1 - p, e);
        found += 1;
    }
    if found != l {
        return None;
    }
    for &(pos, e) in &fixes[..found] {
        block[pos] ^= e;
    }
    Some(found)
}

// ---------------------------------------------------------------- エネルギー拡散

/// 1 + X^14 + X^15 の PRBS。セル 1 を最上位 (ビット 14) に置き、出力はセル 14 とセル 15 の排他的論理和
#[derive(Clone)]
struct Prbs {
    reg: u16,
}

impl Prbs {
    fn new() -> Self {
        // "100101010000000" をセル 1〜15 へ
        Self { reg: 0x4A80 }
    }
    #[inline]
    fn next_byte(&mut self) -> u8 {
        let mut v = 0u8;
        for _ in 0..8 {
            let b = ((self.reg ^ (self.reg >> 1)) & 1) as u8;
            self.reg = (self.reg >> 1) | ((b as u16) << 14);
            v = (v << 1) | b;
        }
        v
    }
}

/// 8 パケットの組のエネルギー拡散 (送信と受信で同じ)。packets は 188 バイトのパケット 8 個で、
/// 先頭のパケットの同期バイトは呼び出し側で扱う
fn disperse_group(packets: &mut [u8]) {
    let mut prbs = Prbs::new();
    for (k, p) in packets.chunks_exact_mut(188).enumerate() {
        if k > 0 {
            // 2 番目以降のパケットの同期バイトの間も PRBS を進めるが、掛けない
            prbs.next_byte();
        }
        for b in &mut p[1..] {
            *b ^= prbs.next_byte();
        }
    }
}

// ---------------------------------------------------------------- 配置

/// 1 軸のグレイ符号 (0, 1, 2, 3 → 00, 01, 11, 10)
const GRAY2: [u8; 4] = [0b00, 0b01, 0b11, 0b10];

/// 象限 1 の点 (i, q はレベルの番号、0 が原点に最も近い) の下位ビット。
/// 64QAM は I の番号から (b2, b0)、Q の番号から (b3, b1) (EN 300 429 図 7)。
/// 256QAM は象限 1 をさらに 4 つに分け、(b5, b4) = (Q が外側, I が外側)。小区画の中は原点に近い角を
/// 0 として外側へ数え、64QAM と同じ規則で (b3〜b0) を置く (図 8、小区画は鏡像に並ぶ)
fn q1_label(levels: u32, i: usize, q: usize) -> u8 {
    let inner = |gi: u8, gq: u8| ((gq >> 1) << 3) | ((gi >> 1) << 2) | ((gq & 1) << 1) | (gi & 1);
    if levels == 8 {
        inner(GRAY2[i], GRAY2[q])
    } else {
        let (oi, oq) = (i >= 4, q >= 4);
        let ii = if oi { 7 - i } else { i };
        let qq = if oq { 7 - q } else { q };
        ((oq as u8) << 5) | ((oi as u8) << 4) | inner(GRAY2[ii], GRAY2[qq])
    }
}

/// 上位 2 ビット (Ik, Qk) と象限の番号 (0〜3 は象限 1〜4、反時計回り)。表 1: 00, 10, 11, 01
const QUADRANT_MSB: [u8; 4] = [0b00, 0b10, 0b11, 0b01];

/// 差動の符号化 (8 節の論理式)。(A, B) と前の (I, Q) から今の (I, Q)
fn diff_encode(ab: u8, prev: u8) -> u8 {
    let (a, b) = ((ab >> 1) & 1, ab & 1);
    let (pi, pq) = ((prev >> 1) & 1, prev & 1);
    let (i, q) = if a ^ b == 0 { (a ^ pi, b ^ pq) } else { (a ^ pq, b ^ pi) };
    (i << 1) | q
}

/// 前の (I, Q) と今の (I, Q) から (A, B) を求める表
fn diff_decode_table() -> [[u8; 4]; 4] {
    let mut t = [[0u8; 4]; 4];
    for prev in 0..4u8 {
        for ab in 0..4u8 {
            t[prev as usize][diff_encode(ab, prev) as usize] = ab;
        }
    }
    t
}

/// 送信側: m ビットの組 (上位 2 ビットは差動の前の A, B) を、整数の座標 (奇数、±(L-1) まで) の点へ置く
pub struct Mapper {
    levels: u32,
    prev: u8,
    /// 象限 1 の下位ビットから (i, q) への表
    q1: Vec<(usize, usize)>,
}

impl Mapper {
    pub fn new(levels: u32) -> Self {
        let half = (levels / 2) as usize;
        let mut q1 = vec![(0, 0); half * half];
        for i in 0..half {
            for q in 0..half {
                q1[q1_label(levels, i, q) as usize] = (i, q);
            }
        }
        Self { levels, prev: 0, q1 }
    }

    pub fn map(&mut self, tuple: u8) -> (i32, i32) {
        let lsb_bits = bits_per_symbol(self.levels) - 2;
        let ab = tuple >> lsb_bits;
        let lsb = tuple & ((1 << lsb_bits) - 1);
        let iq = diff_encode(ab, self.prev);
        self.prev = iq;
        let quad = QUADRANT_MSB.iter().position(|&v| v == iq).unwrap();
        let (i, q) = self.q1[lsb as usize];
        let (mut x, mut y) = (2 * i as i32 + 1, 2 * q as i32 + 1);
        // 象限 1 から反時計回りに quad × 90 度回す
        for _ in 0..quad {
            (x, y) = (-y, x);
        }
        (x, y)
    }
}

pub fn bits_per_symbol(levels: u32) -> u32 {
    if levels == 8 {
        6
    } else {
        8
    }
}

/// 送信側の全体 (試験用): 188 バイトの TS パケットを、整数の座標の点の列にする。
/// packets の数は 8 の倍数で、先頭のパケットが 8 パケットの組の始め
pub struct Encoder {
    levels: u32,
    mapper: Mapper,
    branches: Vec<std::collections::VecDeque<u8>>,
    branch: usize,
    bits: u64,
    nbits: u32,
}

impl Encoder {
    pub fn new(levels: u32) -> Self {
        let branches = (0..INTERLEAVE_I)
            .map(|j| std::iter::repeat(0u8).take(j * INTERLEAVE_M).collect())
            .collect();
        Self { levels, mapper: Mapper::new(levels), branches, branch: 0, bits: 0, nbits: 0 }
    }

    pub fn encode(&mut self, packets: &[u8], out: &mut Vec<(i32, i32)>) {
        assert!(packets.len() % (188 * 8) == 0);
        let m = bits_per_symbol(self.levels);
        for group in packets.chunks_exact(188 * 8) {
            let mut g = group.to_vec();
            disperse_group(&mut g);
            for (k, p) in g.chunks_exact_mut(188).enumerate() {
                p[0] = if k == 0 { 0xB8 } else { 0x47 };
                let cw = rs_encode(p);
                for &byte in cw.iter() {
                    let q = &mut self.branches[self.branch];
                    q.push_back(byte);
                    let o = q.pop_front().unwrap();
                    self.branch = (self.branch + 1) % INTERLEAVE_I;
                    self.bits = (self.bits << 8) | o as u64;
                    self.nbits += 8;
                    while self.nbits >= m {
                        let t = ((self.bits >> (self.nbits - m)) & ((1 << m) - 1)) as u8;
                        self.nbits -= m;
                        out.push(self.mapper.map(t));
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------- 受信

#[derive(Clone, Debug, Default)]
pub struct J83cStats {
    pub symbols: u64,
    /// バイトの境界を捕捉した回数
    pub acquisitions: u64,
    /// 同期バイトが続けて見つからず捕捉し直した回数
    pub sync_losses: u64,
    pub rs_clean: u64,
    pub rs_corrected: u64,
    pub rs_corrected_bytes: u64,
    pub rs_uncorrectable: u64,
    pub packets: u64,
    /// 配置の向き (共役か)。捕捉するまでは未定
    pub conj: Option<bool>,
}

/// 捕捉とみなす、204 バイト間隔で続けて見つかった同期バイトの数
const ACQ_SYNCS: u8 = 6;
/// 捕捉を失ったとみなす、続けて同期バイトでなかった数
const LOSS_SYNCS: u32 = 8;

/// 1 つの向きの判定からバイトの捕捉まで
struct Lane {
    conj: bool,
    levels: u32,
    step_inv: f32,
    prev_msb: u8,
    diff: [[u8; 4]; 4],
    /// 象限 1 の (i, q) から下位ビットへの表
    q1: Vec<u8>,
    bits: u64,
    nbits: u32,
    /// 捕捉前: 204 × 8 ビットの位相ごとに、続けて同期バイトだった数
    run: Vec<u8>,
    bit_index: u64,
    /// 捕捉後: 次のバイトの始めまでのビット数と、同期バイトからのバイトの番号
    locked: bool,
    byte_pos: usize,
    misses: u32,
}

impl Lane {
    fn new(levels: u32, conj: bool) -> Self {
        let half = (levels / 2) as usize;
        let mut q1 = vec![0u8; half * half];
        for i in 0..half {
            for q in 0..half {
                q1[q * half + i] = q1_label(levels, i, q);
            }
        }
        let p = crate::qam::QamProfile { symbol_rate: 0.0, rolloff: 0.0, levels };
        Self {
            conj,
            levels,
            step_inv: 1.0 / p.level_step(),
            prev_msb: 0,
            diff: diff_decode_table(),
            q1,
            bits: 0,
            nbits: 0,
            run: vec![0; RS_N * 8],
            bit_index: 0,
            locked: false,
            byte_pos: 0,
            misses: 0,
        }
    }

    /// シンボルを m ビットの組にする
    #[inline]
    fn demap(&mut self, z: Complex32) -> u8 {
        let z = if self.conj { z.conj() } else { z };
        let l = self.levels as i32;
        // 整数の座標 (奇数) へ寄せる
        let lv = |v: f32| -> i32 {
            let k = ((v * self.step_inv + l as f32 / 2.0) as i32).clamp(0, l - 1);
            2 * k - (l - 1)
        };
        let (mut x, mut y) = (lv(z.re), lv(z.im));
        let quad = match (x > 0, y > 0) {
            (true, true) => 0,
            (false, true) => 1,
            (false, false) => 2,
            (true, false) => 3,
        };
        // 象限 1 へ戻す (時計回りに quad × 90 度)
        for _ in 0..quad {
            (x, y) = (y, -x);
        }
        let half = (self.levels / 2) as usize;
        let (i, q) = (((x - 1) / 2) as usize, ((y - 1) / 2) as usize);
        let lsb = self.q1[q * half + i];
        let msb = QUADRANT_MSB[quad];
        let ab = self.diff[self.prev_msb as usize][msb as usize];
        self.prev_msb = msb;
        (ab << (bits_per_symbol(self.levels) - 2)) | lsb
    }

    /// シンボルを入れ、捕捉後のバイト (同期バイトからの番号つき) を out へ出す。捕捉したら true
    fn push(&mut self, z: Complex32, out: &mut Vec<u8>, stats: &mut J83cStats) -> bool {
        let m = bits_per_symbol(self.levels);
        let t = self.demap(z) as u64;
        self.bits = (self.bits << m) | t;
        self.nbits += m;
        let mut acquired = false;
        if !self.locked {
            // 1 ビットずつ、直近 8 ビットが同期バイトかを位相ごとに数える
            for k in (0..m).rev() {
                let byte = ((self.bits >> k) & 0xff) as u8;
                let phase = (self.bit_index % (RS_N as u64 * 8)) as usize;
                self.bit_index += 1;
                if byte == 0x47 || byte == 0xB8 {
                    self.run[phase] = self.run[phase].saturating_add(1);
                    if self.run[phase] >= ACQ_SYNCS {
                        // このビットで同期バイトが終わった。残りの k ビットが次のバイトの始め
                        self.locked = true;
                        self.nbits = k;
                        self.byte_pos = 1;
                        self.misses = 0;
                        self.run.iter_mut().for_each(|r| *r = 0);
                        stats.acquisitions += 1;
                        stats.conj = Some(self.conj);
                        out.clear();
                        out.push(byte);
                        acquired = true;
                        break;
                    }
                } else {
                    self.run[phase] = 0;
                }
            }
            if !self.locked {
                self.nbits = self.nbits.min(16);
                return false;
            }
        }
        while self.nbits >= 8 {
            let byte = ((self.bits >> (self.nbits - 8)) & 0xff) as u8;
            self.nbits -= 8;
            if self.byte_pos == 0 {
                if byte == 0x47 || byte == 0xB8 {
                    self.misses = 0;
                } else {
                    self.misses += 1;
                    if self.misses >= LOSS_SYNCS {
                        self.locked = false;
                        self.nbits = 0;
                        stats.sync_losses += 1;
                        return acquired;
                    }
                }
            }
            out.push(byte);
            self.byte_pos = (self.byte_pos + 1) % RS_N;
        }
        acquired
    }
}

/// J.83 Annex C の誤り訂正。QamDemod の単位電力のシンボルを入れ、188 バイトの TS パケットを出す。
/// 訂正できないパケットは TEI (2 バイト目の最上位ビット) を立てて出す
pub struct J83cDecoder {
    lanes: Vec<Lane>,
    /// 捕捉した向きの添字
    active: Option<usize>,
    bytes: Vec<u8>,
    branches: Vec<std::collections::VecDeque<u8>>,
    branch: usize,
    /// デインターリーブの出力のうち、捨てる残り (送受のインターリーブの遅延が埋まるまで)
    skip: usize,
    frame: Vec<u8>,
    prbs: Option<(Prbs, usize)>,
    pub stats: J83cStats,
}

impl J83cDecoder {
    /// levels は 1 軸のレベル数 (64QAM は 8、256QAM は 16)
    pub fn new(levels: u32) -> Self {
        assert!(levels == 8 || levels == 16);
        Self {
            lanes: vec![Lane::new(levels, false), Lane::new(levels, true)],
            active: None,
            bytes: Vec::new(),
            branches: Vec::new(),
            branch: 0,
            skip: 0,
            frame: Vec::with_capacity(RS_N),
            prbs: None,
            stats: J83cStats::default(),
        }
    }

    pub fn locked(&self) -> bool {
        self.active.map_or(false, |a| self.lanes[a].locked)
    }

    fn restart_deinterleaver(&mut self) {
        // 受信側の枝 j の遅延は (11 - j) × M
        self.branches = (0..INTERLEAVE_I)
            .map(|j| std::iter::repeat(0u8).take((INTERLEAVE_I - 1 - j) * INTERLEAVE_M).collect())
            .collect();
        self.branch = 0;
        self.skip = INTERLEAVE_DELAY;
        self.frame.clear();
        self.prbs = None;
    }

    pub fn push(&mut self, syms: &[Complex32], ts: &mut Vec<u8>) {
        for &z in syms {
            self.stats.symbols += 1;
            let mut bytes = std::mem::take(&mut self.bytes);
            bytes.clear();
            match self.active {
                None => {
                    for k in 0..self.lanes.len() {
                        if self.lanes[k].push(z, &mut bytes, &mut self.stats) {
                            self.active = Some(k);
                            self.restart_deinterleaver();
                            break;
                        }
                    }
                }
                Some(a) => {
                    let lane = &mut self.lanes[a];
                    let reacquired = lane.push(z, &mut bytes, &mut self.stats);
                    if !lane.locked {
                        // 捕捉を失った。両方の向きで探し直す
                        self.active = None;
                        let levels = lane.levels;
                        self.lanes = vec![Lane::new(levels, false), Lane::new(levels, true)];
                    } else if reacquired {
                        self.restart_deinterleaver();
                    }
                }
            }
            for &b in &bytes {
                self.deinterleave(b, ts);
            }
            self.bytes = bytes;
        }
    }

    fn deinterleave(&mut self, byte: u8, ts: &mut Vec<u8>) {
        let q = &mut self.branches[self.branch];
        q.push_back(byte);
        let o = q.pop_front().unwrap();
        self.branch = (self.branch + 1) % INTERLEAVE_I;
        if self.skip > 0 {
            self.skip -= 1;
            return;
        }
        self.frame.push(o);
        if self.frame.len() == RS_N {
            let mut block: [u8; RS_N] = self.frame[..].try_into().unwrap();
            self.frame.clear();
            self.packet(&mut block, ts);
        }
    }

    fn packet(&mut self, block: &mut [u8; RS_N], ts: &mut Vec<u8>) {
        let ok = match rs_decode(block) {
            Some(0) => {
                self.stats.rs_clean += 1;
                true
            }
            Some(n) => {
                self.stats.rs_corrected += 1;
                self.stats.rs_corrected_bytes += n as u64;
                true
            }
            None => {
                self.stats.rs_uncorrectable += 1;
                false
            }
        };
        let sync = block[0];
        if ok && sync == 0xB8 {
            self.prbs = Some((Prbs::new(), 0));
        }
        // 0xB8 の組の始めを見るまでは拡散を解けないため出さない
        let Some((prbs, index)) = self.prbs.as_mut() else {
            return;
        };
        if *index > 0 {
            prbs.next_byte();
        }
        let start = ts.len();
        ts.push(0x47);
        for &b in &block[1..RS_K] {
            ts.push(b ^ prbs.next_byte());
        }
        if !ok {
            ts[start + 1] |= 0x80;
        }
        *index += 1;
        if *index == 8 {
            // 次の組は 0xB8 のパケットで始め直す。見落としたときは PRBS を進め続けた値を使う
            *prbs = Prbs::new();
            *index = 0;
            // 次の組の始めのパケットの同期バイトは PRBS を進めない
        }
        self.stats.packets += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prbs_matches_dvb_sequence() {
        // EN 300 421 / EN 300 429 の拡散の PRBS は、初期値 "100101010000000" から 0x03, 0xF6, 0x08 で始まる
        let mut p = Prbs::new();
        assert_eq!([p.next_byte(), p.next_byte(), p.next_byte()], [0x03, 0xF6, 0x08]);
        // 周期は 2^15 - 1 ビット
        let mut p = Prbs::new();
        let start = p.reg;
        let mut n = 0u32;
        loop {
            let b = ((p.reg ^ (p.reg >> 1)) & 1) as u16;
            p.reg = (p.reg >> 1) | (b << 14);
            n += 1;
            if p.reg == start {
                break;
            }
        }
        assert_eq!(n, 32767);
    }

    #[test]
    fn diff_code_is_rotation_invariant() {
        // 配置全体が 90 度回ると (I, Q) の象限が一斉に 1 つずれる。差動の復号の結果は変わらない
        let t = diff_decode_table();
        let rot = |v: u8| QUADRANT_MSB[(QUADRANT_MSB.iter().position(|&x| x == v).unwrap() + 1) % 4];
        for prev in 0..4u8 {
            for cur in 0..4u8 {
                assert_eq!(t[prev as usize][cur as usize], t[rot(prev) as usize][rot(cur) as usize]);
            }
        }
    }
}
