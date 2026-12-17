//! 小型 Entity Transformer（.etbin, SVWB_ET1）のネイティブ Rust 推論エンジン。
//!
//! - 外部クレート依存ゼロの純粋 Rust f32 実装。
//! - パディングトークンを計算せず、局面の有効トークン数 L_act <= 32 のみ動的長で処理する。
//! - 静的カード属性は Python 書き出し時に `card_emb + static_proj(static_table)` へ事前合成済み。
//! - Value Head（`eval`）と Pointer Policy Head（`score_actions`）の両方に対応する。

use super::valuenet::{
    board_state_features, f16_to_f32, state_scalars, ValuePhase, N_STATE_SCALARS, SCALARS,
};
use crate::data::{data, Kw, AMBUSH, BANE, BARRIER, KEYWORD_NAMES, WARD};
use crate::state::*;
use std::cell::RefCell;

pub const ETBIN_MAGIC: &[u8; 8] = b"SVWB_ET1";

const ZONE_GLOBAL: usize = 1;
const ZONE_MY_HAND: usize = 2;
const ZONE_MY_BOARD: usize = 3;
const ZONE_OPP_BOARD: usize = 4;
const ZONE_MY_CREST: usize = 5;
const ZONE_OPP_CREST: usize = 6;
const ZONE_OPP_REVEALED: usize = 7;
const ZONE_MY_DECK_SUM: usize = 8;
const ZONE_MY_GRAVE_SUM: usize = 9;
const ZONE_OPP_GRAVE_SUM: usize = 10;
const NUM_TOKEN_ZONES: usize = 11;
/// トークンの数値の特徴の数（この並びの先頭 dyn_dim 個をモデルが使う。20 個までは 2026-12-11 より前のモデル）
const ENTITY_DYN_DIM: usize = 31;
/// meta に dyn_dim の無い（2026-12-11 より前の）モデルの特徴の数
const LEGACY_DYN_DIM: usize = 20;
const MAX_TOKENS: usize = 35;
/// Policy の行動の種類の数（0〜7 はメインフェーズの手、8 は選択待ちの Choose、9〜12 は Mode の 0〜3 番目以降。2026-12-17）
const NUM_ACTION_TYPES: usize = 13;
/// meta に n_action_types の無い（2026-12-17 より前の）モデルの行動の種類の数。選択待ちの手は採点できない
const LEGACY_ACTION_TYPES: usize = 8;
const ACTION_CHOOSE: u8 = 8;
const ACTION_MODE: u8 = 9;

#[derive(serde::Deserialize)]
struct EtBinMeta {
    kind: String,
    version: i32,
    vocab: Vec<String>,
    scalars: Vec<String>,
    d_model: usize,
    n_heads: usize,
    n_layers: usize,
    d_ff: usize,
    a: f64,
    c: f64,
    #[serde(default)]
    has_policy: bool,
    #[serde(default)]
    policy_d_head: usize,
    #[serde(rename = "baseWeights", default)]
    pub base_weights: serde_json::Map<String, serde_json::Value>,
    /// トークンの数値の特徴の数（無ければ LEGACY_DYN_DIM）
    #[serde(default = "legacy_dyn_dim")]
    dyn_dim: usize,
    /// Policy の行動の種類の数（無ければ LEGACY_ACTION_TYPES）
    #[serde(default = "legacy_action_types")]
    n_action_types: usize,
}

fn legacy_dyn_dim() -> usize {
    LEGACY_DYN_DIM
}

fn legacy_action_types() -> usize {
    LEGACY_ACTION_TYPES
}

struct EncoderLayer {
    norm1_w: Vec<f32>,
    norm1_b: Vec<f32>,
    in_proj_w: Vec<f32>,  // [3*d, d]
    in_proj_b: Vec<f32>,  // [3*d]
    out_proj_w: Vec<f32>, // [d, d]
    out_proj_b: Vec<f32>, // [d]
    norm2_w: Vec<f32>,
    norm2_b: Vec<f32>,
    lin1_w: Vec<f32>, // [d_ff, d]
    lin1_b: Vec<f32>, // [d_ff]
    lin2_w: Vec<f32>, // [d, d_ff]
    lin2_b: Vec<f32>, // [d]
}

struct PolicyWeights {
    d_head: usize,
    n_types: usize,
    type_emb: Vec<f32>, // [n_types, d]
    q_w: Vec<f32>,      // [d_head, d]
    q_b: Vec<f32>,      // [d_head]
    k_w: Vec<f32>,      // [d_head, d]
    k_b: Vec<f32>,      // [d_head]
    mlp0_w: Vec<f32>,   // [d, 3*d]
    mlp0_b: Vec<f32>,   // [d]
    mlp2_w: Vec<f32>,   // [d]
    mlp2_b: f32,
}

pub struct EntityNet {
    vocab_card: Vec<usize>,  // 0 = PAD/UNK, 1..=vocab_len
    vocab_crest: Vec<usize>, // 0 = PAD/UNK, 1..=vocab_len
    scalar_slot: [Option<usize>; SCALARS.len()],
    n_scalars: usize,
    d_model: usize,
    n_heads: usize,
    d_ff: usize,
    card_emb: Vec<f32>, // [(vocab+1), d]（静的属性合成済み）
    zone_emb: Vec<f32>, // [NUM_TOKEN_ZONES, d]
    dyn_w: Vec<f32>,    // [d, dyn_dim]
    dyn_b: Vec<f32>,    // [d]
    dyn_dim: usize,
    global_w: Vec<f32>,  // [d, n_scalars]
    global_b: Vec<f32>,  // [d]
    in_norm_w: Vec<f32>, // [d]
    in_norm_b: Vec<f32>, // [d]
    layers: Vec<EncoderLayer>,
    out_norm_w: Vec<f32>,
    out_norm_b: Vec<f32>,
    val0_w: Vec<f32>, // [d, 2*d]
    val0_b: Vec<f32>, // [d]
    val2_w: Vec<f32>, // [d]
    val2_b: f32,
    a: f64,
    c: f64,
    policy: Option<PolicyWeights>,
    pub base_weights: serde_json::Map<String, serde_json::Value>,
}

/// 推論用スレッドローカル作業バッファ（アロケーションゼロ化）
#[derive(Default)]
struct WorkBuf {
    x: Vec<f32>,        // [L, d]
    normed: Vec<f32>,   // [L, d]
    qkv: Vec<f32>,      // [L, 3*d]
    attn_out: Vec<f32>, // [L, d]
    scores: Vec<f32>,   // [L]
    ff: Vec<f32>,       // [d_ff]
    val_in: Vec<f32>,   // [2*d]
    val_h: Vec<f32>,    // [d]
    pol_tmp: Vec<f32>,  // [3*d]
    pol_q: Vec<f32>,    // [d_head]
    pol_k: Vec<f32>,    // [d_head]
    pol_h: Vec<f32>,    // [d]
    /// 山札・墓地のサマリーに入れるカードの語彙の添字
    sum_ids: Vec<usize>,
}

thread_local! {
    static WORK: RefCell<WorkBuf> = RefCell::new(WorkBuf::default());
}

fn read_vec(cursor: &mut &[u8], count: usize, dtype: u8) -> Result<Vec<f32>, String> {
    let elem = if dtype == 1 { 4 } else { 2 };
    let need = count
        .checked_mul(elem)
        .ok_or_else(|| "ETBIN の要素数が大きすぎます".to_string())?;
    if cursor.len() < need {
        return Err("ETBIN の重みデータが途中で切れています".into());
    }
    let (chunk, rest) = cursor.split_at(need);
    *cursor = rest;
    let mut out = Vec::with_capacity(count);
    if dtype == 1 {
        for b in chunk.as_chunks::<4>().0 {
            out.push(f32::from_le_bytes(*b));
        }
    } else {
        for b in chunk.as_chunks::<2>().0 {
            out.push(f16_to_f32(u16::from_le_bytes(*b)));
        }
    }
    Ok(out)
}

#[inline]
fn gelu(x: f32) -> f32 {
    // tanh 近似の GELU（学習側 scripts/entity_transformer.py も approximate="tanh" で同じ式）
    0.5 * x * (1.0 + (0.797_884_6 * (x + 0.044_715 * x * x * x)).tanh())
}

/// 内積。8 本の足し込みに分けて、コンパイラが SIMD にまとめられる形にする
/// （分け方は固定なので、CPU によらず同じ結果になる。FMA や実行時の命令の切り替えは使わない）
#[inline]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut acc = [0.0f32; 8];
    let (ca, ra) = a.as_chunks::<8>();
    let (cb, rb) = b.as_chunks::<8>();
    for (x, y) in ca.iter().zip(cb) {
        for ((s, &xv), &yv) in acc.iter_mut().zip(x).zip(y) {
            *s += xv * yv;
        }
    }
    let mut tail = 0.0f32;
    for (&x, &y) in ra.iter().zip(rb) {
        tail += x * y;
    }
    ((acc[0] + acc[1]) + (acc[2] + acc[3])) + ((acc[4] + acc[5]) + (acc[6] + acc[7])) + tail
}

/// y[out_dim] = W[out_dim, in_dim] @ x[in_dim] + bias[out_dim]
#[inline]
fn linear(w: &[f32], b: &[f32], x: &[f32], y: &mut [f32]) {
    let in_dim = x.len();
    for (o, (&bi, yv)) in b.iter().zip(y.iter_mut()).enumerate() {
        *yv = bi + dot(&w[o * in_dim..(o + 1) * in_dim], x);
    }
}

/// LayerNorm (eps = 1e-5)
#[inline]
fn layer_norm_vec(x: &[f32], w: &[f32], b: &[f32], out: &mut [f32]) {
    let n = x.len() as f32;
    let mut mean = 0.0f32;
    for &v in x {
        mean += v;
    }
    mean /= n;
    let mut var = 0.0f32;
    for &v in x {
        let d = v - mean;
        var += d * d;
    }
    let inv_std = 1.0 / (var / n + 1e-5).sqrt();
    for (((&xv, &wv), &bv), ov) in x.iter().zip(w).zip(b).zip(out.iter_mut()) {
        *ov = (xv - mean) * inv_std * wv + bv;
    }
}

impl EntityNet {
    pub fn load(path: &str) -> Result<EntityNet, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("{path} を読めません: {e}"))?;
        EntityNet::from_etbin(&bytes).map_err(|e| format!("{path}: {e}"))
    }

    pub fn from_etbin(bytes: &[u8]) -> Result<EntityNet, String> {
        if bytes.len() < 16 || !bytes.starts_with(ETBIN_MAGIC) {
            return Err("ETBIN のヘッダが不正です".into());
        }
        let dtype = bytes[8];
        if dtype != 1 && dtype != 2 {
            return Err(format!("ETBIN の dtype が未対応です: {dtype}"));
        }
        let meta_len = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
        let payload_start = 16usize
            .checked_add(meta_len)
            .ok_or_else(|| "ETBIN のメタデータ長が不正です".to_string())?;
        if bytes.len() < payload_start {
            return Err("ETBIN のメタデータが途中で切れています".into());
        }
        let meta: EtBinMeta = serde_json::from_slice(&bytes[16..payload_start])
            .map_err(|e| format!("ETBIN のメタデータ JSON が不正です: {e}"))?;
        if meta.kind != "entity-transformer" || meta.version != 1 {
            return Err("ETBIN の kind・version が違います".into());
        }
        let d = meta.d_model;
        let d_ff = meta.d_ff;
        if d == 0 || meta.n_heads == 0 || !d.is_multiple_of(meta.n_heads) {
            return Err("ETBIN の d_model / n_heads が不正です".into());
        }
        if !(LEGACY_DYN_DIM..=ENTITY_DYN_DIM).contains(&meta.dyn_dim) {
            return Err(format!("ETBIN の dyn_dim が不正です: {}", meta.dyn_dim));
        }
        if !(LEGACY_ACTION_TYPES..=NUM_ACTION_TYPES).contains(&meta.n_action_types) {
            return Err(format!(
                "ETBIN の n_action_types が不正です: {}",
                meta.n_action_types
            ));
        }

        let mut scalar_slot = [None; SCALARS.len()];
        let mut j = 0;
        for (k, name) in meta.scalars.iter().enumerate() {
            while j < SCALARS.len() && SCALARS[j] != name {
                j += 1;
            }
            if j == SCALARS.len() {
                return Err(format!("ETBIN の scalars の並びが不正です: {name}"));
            }
            scalar_slot[j] = Some(k);
            j += 1;
        }
        let n_scalars = meta.scalars.len();
        let vocab_plus = meta.vocab.len() + 1;

        let mut cur = &bytes[payload_start..];
        let card_emb = read_vec(&mut cur, vocab_plus * d, dtype)?;
        let zone_emb = read_vec(&mut cur, NUM_TOKEN_ZONES * d, dtype)?;
        let dyn_w = read_vec(&mut cur, d * meta.dyn_dim, dtype)?;
        let dyn_b = read_vec(&mut cur, d, dtype)?;
        let global_w = read_vec(&mut cur, d * n_scalars, dtype)?;
        let global_b = read_vec(&mut cur, d, dtype)?;
        let in_norm_w = read_vec(&mut cur, d, dtype)?;
        let in_norm_b = read_vec(&mut cur, d, dtype)?;

        let mut layers = Vec::with_capacity(meta.n_layers);
        for _ in 0..meta.n_layers {
            layers.push(EncoderLayer {
                norm1_w: read_vec(&mut cur, d, dtype)?,
                norm1_b: read_vec(&mut cur, d, dtype)?,
                in_proj_w: read_vec(&mut cur, 3 * d * d, dtype)?,
                in_proj_b: read_vec(&mut cur, 3 * d, dtype)?,
                out_proj_w: read_vec(&mut cur, d * d, dtype)?,
                out_proj_b: read_vec(&mut cur, d, dtype)?,
                norm2_w: read_vec(&mut cur, d, dtype)?,
                norm2_b: read_vec(&mut cur, d, dtype)?,
                lin1_w: read_vec(&mut cur, d_ff * d, dtype)?,
                lin1_b: read_vec(&mut cur, d_ff, dtype)?,
                lin2_w: read_vec(&mut cur, d * d_ff, dtype)?,
                lin2_b: read_vec(&mut cur, d, dtype)?,
            });
        }
        let out_norm_w = read_vec(&mut cur, d, dtype)?;
        let out_norm_b = read_vec(&mut cur, d, dtype)?;
        let val0_w = read_vec(&mut cur, d * 2 * d, dtype)?;
        let val0_b = read_vec(&mut cur, d, dtype)?;
        let val2_w = read_vec(&mut cur, d, dtype)?;
        let val2_b = read_vec(&mut cur, 1, dtype)?[0];

        let policy = if meta.has_policy {
            let dh = meta.policy_d_head;
            Some(PolicyWeights {
                d_head: dh,
                n_types: meta.n_action_types,
                type_emb: read_vec(&mut cur, meta.n_action_types * d, dtype)?,
                q_w: read_vec(&mut cur, dh * d, dtype)?,
                q_b: read_vec(&mut cur, dh, dtype)?,
                k_w: read_vec(&mut cur, dh * d, dtype)?,
                k_b: read_vec(&mut cur, dh, dtype)?,
                mlp0_w: read_vec(&mut cur, d * 3 * d, dtype)?,
                mlp0_b: read_vec(&mut cur, d, dtype)?,
                mlp2_w: read_vec(&mut cur, d, dtype)?,
                mlp2_b: read_vec(&mut cur, 1, dtype)?[0],
            })
        } else {
            None
        };

        if !cur.is_empty() {
            return Err(format!("ETBIN の末尾に余分なデータ ({} bytes)", cur.len()));
        }

        let gd = data();
        let mut vocab_card = vec![0usize; gd.cards.len()];
        let mut vocab_crest = vec![0usize; gd.crests.len()];
        for (k, id) in meta.vocab.iter().enumerate() {
            if let Some(c) = id.strip_prefix("crest:") {
                if let Some(n) = gd.crests.iter().position(|x| x.id == c) {
                    vocab_crest[n] = k + 1;
                }
            } else if let Some(&c) = gd.card_by_id.get(id) {
                vocab_card[c as usize] = k + 1;
            }
        }

        Ok(EntityNet {
            vocab_card,
            vocab_crest,
            scalar_slot,
            n_scalars,
            d_model: d,
            n_heads: meta.n_heads,
            d_ff,
            card_emb,
            zone_emb,
            dyn_w,
            dyn_b,
            dyn_dim: meta.dyn_dim,
            global_w,
            global_b,
            in_norm_w,
            in_norm_b,
            layers,
            out_norm_w,
            out_norm_b,
            val0_w,
            val0_b,
            val2_w,
            val2_b,
            a: meta.a,
            c: meta.c,
            policy,
            base_weights: meta.base_weights,
        })
    }

    pub fn has_policy(&self) -> bool {
        self.policy.is_some()
    }

    /// 局面を動的長トークン列へエンコードし、Transformer Encoder を通した文脈化表現を `buf.x[0..l_act * d]` に格納する。
    fn encode_forward(
        &self,
        s: &GameState,
        p: PlayerIndex,
        phase: ValuePhase,
        buf: &mut WorkBuf,
    ) -> usize {
        let d = self.d_model;
        let me = &s.players[p];
        let opp = &s.players[opponent(p)];

        // 1. スカラー特徴の構築（valuenet.rs と同一スケール）
        let mut sums = [[0.0f32; 6]; 2];
        for (side, pl) in [me, opp].into_iter().enumerate() {
            for c in pl.board.iter().filter(|c| c.is_follower) {
                let atk = c.attack_value() as f32 / 5.0;
                let def = c.defense.max(0) as f32 / 5.0;
                let t = &mut sums[side];
                t[0] += atk;
                t[1] += def;
                for (j, k) in [WARD, BANE, BARRIER, AMBUSH].into_iter().enumerate() {
                    if c.has_keyword(k) {
                        t[2 + j] += 1.0;
                    }
                }
            }
        }
        let b = |x: bool| if x { 1.0f32 } else { 0.0f32 };
        let (m, o) = (&sums[0], &sums[1]);
        let head: [f32; SCALARS.len() - N_STATE_SCALARS] = [
            me.leader_hp as f32 / 20.0,
            opp.leader_hp as f32 / 20.0,
            me.max_pp as f32 / 10.0,
            opp.max_pp as f32 / 10.0,
            me.turn_count as f32 / 10.0,
            opp.turn_count as f32 / 10.0,
            me.pp as f32 / 10.0,
            me.ep as f32 / 3.0,
            me.sep as f32 / 2.0,
            opp.ep as f32 / 3.0,
            opp.sep as f32 / 2.0,
            b(me.extra_pp_available),
            b(opp.extra_pp_available),
            me.hand.len() as f32 / 9.0,
            opp.hand.len() as f32 / 9.0,
            me.deck.len() as f32 / 40.0,
            opp.deck.len() as f32 / 40.0,
            me.graveyard.min(30) as f32 / 20.0,
            opp.graveyard.min(30) as f32 / 20.0,
            b(phase != ValuePhase::End),
            b(s.first == p),
            m[0] / 4.0,
            m[1] / 4.0,
            o[0] / 4.0,
            o[1] / 4.0,
            m[2] / 2.0,
            o[2] / 2.0,
            m[3] / 2.0,
            o[3] / 2.0,
            m[4] / 2.0,
            o[4] / 2.0,
            m[5] / 2.0,
            o[5] / 2.0,
            b(phase == ValuePhase::Imagined),
            me.ext.entered.len() as f32 / 20.0,
            opp.ext.entered.len() as f32 / 20.0,
            me.ext.evolved_count as f32 / 5.0,
            opp.ext.evolved_count as f32 / 5.0,
            me.ext.faith.as_ref().map_or(0.0, |f| f.value as f32 / 10.0),
            opp.ext
                .faith
                .as_ref()
                .map_or(0.0, |f| f.value as f32 / 10.0),
            me.ext.played_costs.count_ones() as f32 / 10.0,
            opp.ext.played_costs.count_ones() as f32 / 10.0,
        ];
        // それまで見ていなかった状態（valuenet.rs の state_scalars。持たないモデルでは回さない）
        let tail = if self.scalar_slot[head.len()..].iter().any(Option::is_some) {
            state_scalars(me, opp).map(|x| x as f32)
        } else {
            [0.0f32; N_STATE_SCALARS]
        };
        let mut sc = [0.0f32; SCALARS.len()];
        for (j, &xv) in head.iter().chain(&tail).enumerate() {
            if let Some(slot) = self.scalar_slot[j] {
                sc[slot] = xv;
            }
        }

        // 2. トークン埋め込みを動的長 L_act で直接構築
        buf.x.clear();
        buf.x.resize(MAX_TOKENS * d, 0.0);

        // Token 0: Global
        let g_dst = &mut buf.x[0..d];
        linear(&self.global_w, &self.global_b, &sc[..self.n_scalars], g_dst);
        let gz = &self.zone_emb[ZONE_GLOBAL * d..(ZONE_GLOBAL + 1) * d];
        for (o, &z) in g_dst.iter_mut().zip(gz) {
            *o += z;
        }
        let mut l_act = 1usize;

        let push_token = |l_act: &mut usize,
                          x_buf: &mut [f32],
                          cid: usize,
                          zid: usize,
                          dyn_f: &[f32; ENTITY_DYN_DIM]| {
            if *l_act >= MAX_TOKENS {
                return;
            }
            let off = *l_act * d;
            let dst = &mut x_buf[off..off + d];
            linear(&self.dyn_w, &self.dyn_b, &dyn_f[..self.dyn_dim], dst);
            let ce = &self.card_emb[cid * d..(cid + 1) * d];
            let ze = &self.zone_emb[zid * d..(zid + 1) * d];
            for ((o, &c), &z) in dst.iter_mut().zip(ce).zip(ze) {
                *o += c + z;
            }
            *l_act += 1;
        };

        // 場のカード（自分→相手）
        for (pl, zid) in [(me, ZONE_MY_BOARD), (opp, ZONE_OPP_BOARD)] {
            for c in &pl.board {
                let mut df = [0.0f32; ENTITY_DYN_DIM];
                if c.is_follower {
                    df[0] = 1.0;
                    df[1] = c.attack_value() as f32 / 5.0;
                    df[2] = c.defense as f32 / 5.0;
                    df[3] = (c.max_defense - c.defense).max(0) as f32 / 5.0;
                    df[4] = b(c.evolve == Evolve::Evolved);
                    df[5] = b(c.evolve == Evolve::SuperEvolved);
                    df[18] = (c.max_attacks - 1) as f32;
                    df[19] = b(c.cannot_attack_until.is_some());
                } else {
                    df[7] = c.countdown.unwrap_or(0) as f32 / 3.0;
                    df[8] = c.sigils.unwrap_or(0) as f32 / 3.0;
                }
                // 20〜26: それまで見ていなかった状態（能力を失った・結晶・攻撃できない・証拠 等。valuenet.rs と同じ値）
                df[20..27].copy_from_slice(&board_state_features(c));
                for (i, slot) in df[9..9 + KEYWORD_NAMES.len()].iter_mut().enumerate() {
                    *slot = b(c.has_keyword(Kw::one(i as u16)));
                }
                push_token(
                    &mut l_act,
                    &mut buf.x,
                    self.vocab_card[c.card as usize],
                    zid,
                    &df,
                );
            }
        }
        // 自分の手札
        for h in &me.hand {
            let mut df = [0.0f32; ENTITY_DYN_DIM];
            df[6] = h.boosts.min(10) as f32 / 5.0;
            // 21: 【ラストワード】を失った、27〜30: コストの変化（下がれば正）・バフ・奥義ゲージ
            df[21] = b(h.ext.lost_last_words);
            df[27] = (card(h.card).cost - hand_cost(h)) as f32 / 5.0;
            df[28] = h.attack_mod as f32 / 5.0;
            df[29] = h.defense_mod as f32 / 5.0;
            df[30] = h.ext.gauge_evolves as f32 / 5.0;
            push_token(
                &mut l_act,
                &mut buf.x,
                self.vocab_card[h.card as usize],
                ZONE_MY_HAND,
                &df,
            );
        }
        // クレスト（自分→相手）
        let zero_df = [0.0f32; ENTITY_DYN_DIM];
        for c in &me.crests {
            push_token(
                &mut l_act,
                &mut buf.x,
                self.vocab_crest[c.crest as usize],
                ZONE_MY_CREST,
                &zero_df,
            );
        }
        for c in &opp.crests {
            push_token(
                &mut l_act,
                &mut buf.x,
                self.vocab_crest[c.crest as usize],
                ZONE_OPP_CREST,
                &zero_df,
            );
        }
        // 公開済み相手手札
        for h in &opp.hand {
            if h.revealed {
                push_token(
                    &mut l_act,
                    &mut buf.x,
                    self.vocab_card[h.card as usize],
                    ZONE_OPP_REVEALED,
                    &zero_df,
                );
            }
        }
        // 17 ゾーンサマリートークン（自分の残り山札・自分の墓地・相手の墓地：各カード埋め込みの平均＋ゾーン埋め込み）
        let push_summary =
            |l_act: &mut usize, x_buf: &mut [f32], zid: usize, card_ids: &[usize]| {
                if card_ids.is_empty() || *l_act >= MAX_TOKENS {
                    return;
                }
                let off = *l_act * d;
                let dst = &mut x_buf[off..off + d];
                let ze = &self.zone_emb[zid * d..(zid + 1) * d];
                for (o, (&zb, &db)) in dst.iter_mut().zip(ze.iter().zip(&self.dyn_b)) {
                    *o = zb + db;
                }
                let inv = 1.0 / card_ids.len() as f32;
                for &cid in card_ids {
                    let ce = &self.card_emb[cid * d..(cid + 1) * d];
                    for (o, &cv) in dst.iter_mut().zip(ce) {
                        *o += cv * inv;
                    }
                }
                *l_act += 1;
            };
        // 添字の並びは使い回しのバッファに作る（推論のたびに確保しない）
        buf.sum_ids.clear();
        buf.sum_ids
            .extend(me.deck.iter().map(|c| self.vocab_card[c.card as usize]));
        push_summary(&mut l_act, &mut buf.x, ZONE_MY_DECK_SUM, &buf.sum_ids);
        buf.sum_ids.clear();
        buf.sum_ids.extend(
            me.graveyard_followers
                .iter()
                .chain(me.destroyed_amulets.iter())
                .map(|&c| self.vocab_card[c as usize]),
        );
        push_summary(&mut l_act, &mut buf.x, ZONE_MY_GRAVE_SUM, &buf.sum_ids);
        buf.sum_ids.clear();
        buf.sum_ids.extend(
            opp.graveyard_followers
                .iter()
                .chain(opp.destroyed_amulets.iter())
                .map(|&c| self.vocab_card[c as usize]),
        );
        push_summary(&mut l_act, &mut buf.x, ZONE_OPP_GRAVE_SUM, &buf.sum_ids);

        // 3. in_norm
        buf.normed.resize(l_act * d, 0.0);
        for t in 0..l_act {
            layer_norm_vec(
                &buf.x[t * d..(t + 1) * d],
                &self.in_norm_w,
                &self.in_norm_b,
                &mut buf.normed[t * d..(t + 1) * d],
            );
        }
        buf.x[..l_act * d].copy_from_slice(&buf.normed[..l_act * d]);

        // 4. Pre-LN Transformer Encoder Layers
        let n_heads = self.n_heads;
        let head_dim = d / n_heads;
        let scale = 1.0 / (head_dim as f32).sqrt();
        buf.qkv.resize(l_act * 3 * d, 0.0);
        buf.attn_out.resize(l_act * d, 0.0);
        buf.scores.resize(l_act, 0.0);
        buf.ff.resize(self.d_ff, 0.0);

        for layer in &self.layers {
            // (a) norm1 -> QKV
            for t in 0..l_act {
                layer_norm_vec(
                    &buf.x[t * d..(t + 1) * d],
                    &layer.norm1_w,
                    &layer.norm1_b,
                    &mut buf.normed[t * d..(t + 1) * d],
                );
                linear(
                    &layer.in_proj_w,
                    &layer.in_proj_b,
                    &buf.normed[t * d..(t + 1) * d],
                    &mut buf.qkv[t * 3 * d..(t + 1) * 3 * d],
                );
            }
            // (b) Multi-Head Self-Attention
            for v in &mut buf.attn_out[..l_act * d] {
                *v = 0.0;
            }
            for h in 0..n_heads {
                let h_off = h * head_dim;
                for i in 0..l_act {
                    let qi = &buf.qkv[i * 3 * d + h_off..i * 3 * d + h_off + head_dim];
                    let mut max_s = f32::NEG_INFINITY;
                    for j in 0..l_act {
                        let kj = &buf.qkv[j * 3 * d + d + h_off..j * 3 * d + d + h_off + head_dim];
                        let sc_ij = dot(qi, kj) * scale;
                        buf.scores[j] = sc_ij;
                        if sc_ij > max_s {
                            max_s = sc_ij;
                        }
                    }
                    let mut sum_e = 0.0f32;
                    for s in &mut buf.scores[..l_act] {
                        *s = (*s - max_s).exp();
                        sum_e += *s;
                    }
                    let inv = 1.0 / sum_e;
                    let out_i = &mut buf.attn_out[i * d + h_off..i * d + h_off + head_dim];
                    for j in 0..l_act {
                        let w_ij = buf.scores[j] * inv;
                        let vj = &buf.qkv
                            [j * 3 * d + 2 * d + h_off..j * 3 * d + 2 * d + h_off + head_dim];
                        for (o, &vv) in out_i.iter_mut().zip(vj) {
                            *o += w_ij * vv;
                        }
                    }
                }
            }
            // (c) out_proj + residual
            for t in 0..l_act {
                linear(
                    &layer.out_proj_w,
                    &layer.out_proj_b,
                    &buf.attn_out[t * d..(t + 1) * d],
                    &mut buf.normed[t * d..(t + 1) * d],
                );
                let xt = &mut buf.x[t * d..(t + 1) * d];
                let rt = &buf.normed[t * d..(t + 1) * d];
                for (xv, &rv) in xt.iter_mut().zip(rt) {
                    *xv += rv;
                }
            }
            // (d) norm2 -> FFN(GELU) + residual
            for t in 0..l_act {
                layer_norm_vec(
                    &buf.x[t * d..(t + 1) * d],
                    &layer.norm2_w,
                    &layer.norm2_b,
                    &mut buf.normed[t * d..(t + 1) * d],
                );
                linear(
                    &layer.lin1_w,
                    &layer.lin1_b,
                    &buf.normed[t * d..(t + 1) * d],
                    &mut buf.ff,
                );
                for v in &mut buf.ff {
                    *v = gelu(*v);
                }
                linear(
                    &layer.lin2_w,
                    &layer.lin2_b,
                    &buf.ff,
                    &mut buf.normed[t * d..(t + 1) * d],
                );
                let xt = &mut buf.x[t * d..(t + 1) * d];
                let rt = &buf.normed[t * d..(t + 1) * d];
                for (xv, &rv) in xt.iter_mut().zip(rt) {
                    *xv += rv;
                }
            }
        }

        // 5. out_norm
        for t in 0..l_act {
            layer_norm_vec(
                &buf.x[t * d..(t + 1) * d],
                &self.out_norm_w,
                &self.out_norm_b,
                &mut buf.normed[t * d..(t + 1) * d],
            );
        }
        buf.x[..l_act * d].copy_from_slice(&buf.normed[..l_act * d]);
        l_act
    }

    /// 探索の extraEval（評価の点数の単位の補正: `(c + z) / a`）
    pub fn eval(&self, s: &GameState, p: PlayerIndex, phase: ValuePhase) -> f64 {
        if s.phase == Phase::Ended {
            return 0.0;
        }
        let d = self.d_model;
        WORK.with(|cell| {
            let buf = &mut *cell.borrow_mut();
            let l_act = self.encode_forward(s, p, phase, buf);

            buf.val_in.resize(2 * d, 0.0);
            buf.val_in[0..d].copy_from_slice(&buf.x[0..d]);
            for v in &mut buf.val_in[d..2 * d] {
                *v = 0.0;
            }
            if l_act > 1 {
                let inv = 1.0 / (l_act - 1) as f32;
                for t in 1..l_act {
                    let xt = &buf.x[t * d..(t + 1) * d];
                    for (acc, &xv) in buf.val_in[d..2 * d].iter_mut().zip(xt) {
                        *acc += xv * inv;
                    }
                }
            }
            buf.val_h.resize(d, 0.0);
            linear(&self.val0_w, &self.val0_b, &buf.val_in, &mut buf.val_h);
            for v in &mut buf.val_h {
                *v = gelu(*v);
            }
            let z = self.val2_b + dot(&self.val2_w, &buf.val_h);
            (self.c + z as f64) / self.a
        })
    }

    /// Policy がこの手を採点できるか（マリガンは採点しない。選択待ちの Choose・Mode は 2026-12-17 より後のモデルだけ）
    pub fn can_score(&self, s: &GameState, p: PlayerIndex, a: &Action) -> bool {
        match (&self.policy, encode_action_pointer(s, p, a)) {
            (Some(pw), Some((atype, _, _))) => (atype as usize) < pw.n_types,
            _ => false,
        }
    }

    /// Pointer Policy Head で候補行動列のロジットを一括採点する（has_policy() == false なら None。採点できない手は 0）
    pub fn score_actions(
        &self,
        s: &GameState,
        p: PlayerIndex,
        phase: ValuePhase,
        actions: &[Action],
    ) -> Option<Vec<f32>> {
        let pw = self.policy.as_ref()?;
        let d = self.d_model;
        let dh = pw.d_head;
        let scale = 1.0 / (dh as f32).sqrt();
        Some(WORK.with(|cell| {
            let buf = &mut *cell.borrow_mut();
            let l_act = self.encode_forward(s, p, phase, buf);
            buf.pol_tmp.resize(3 * d, 0.0);
            buf.pol_q.resize(dh, 0.0);
            buf.pol_k.resize(dh, 0.0);
            buf.pol_h.resize(d, 0.0);

            let mut out = Vec::with_capacity(actions.len());
            for a in actions {
                let Some((atype, src_u8, dst_u8)) =
                    encode_action_pointer(s, p, a).filter(|t| (t.0 as usize) < pw.n_types)
                else {
                    out.push(0.0);
                    continue;
                };
                let src = (src_u8 as usize).min(l_act.saturating_sub(1));
                let dst = (dst_u8 as usize).min(l_act.saturating_sub(1));
                let t_emb = &pw.type_emb[atype as usize * d..(atype as usize + 1) * d];
                let h_global = &buf.x[0..d];
                let h_src = &buf.x[src * d..(src + 1) * d];
                let h_dst = &buf.x[dst * d..(dst + 1) * d];

                // pol_tmp[0..d] = h_src + t_emb (q_proj 用)
                for i in 0..d {
                    buf.pol_tmp[i] = h_src[i] + t_emb[i];
                }
                linear(&pw.q_w, &pw.q_b, &buf.pol_tmp[0..d], &mut buf.pol_q);
                linear(&pw.k_w, &pw.k_b, h_dst, &mut buf.pol_k);
                let bilinear = dot(&buf.pol_q, &buf.pol_k) * scale;

                // pol_tmp = [h_global + t_emb, h_src, h_dst]
                for i in 0..d {
                    buf.pol_tmp[i] = h_global[i] + t_emb[i];
                    buf.pol_tmp[d + i] = h_src[i];
                    buf.pol_tmp[2 * d + i] = h_dst[i];
                }
                linear(&pw.mlp0_w, &pw.mlp0_b, &buf.pol_tmp, &mut buf.pol_h);
                for v in &mut buf.pol_h {
                    *v = gelu(*v);
                }
                let unary = pw.mlp2_b + dot(&pw.mlp2_w, &buf.pol_h);
                out.push(bilinear + unary);
            }
            out
        }))
    }
}

/// 任意のメインフェーズ行動と選択待ちの手を EntityNet のトークン添字 `(action_type, src_token, dst_token)` へ写像する。
/// トークン順は `encode_forward` と完全一致（0: Global, 1..: 自分場, 相手場, 自分手札）。
/// 選択待ちの Choose は、選んだカードの 1 枚目と 2 枚目のトークン（場・手札に無いカードと 3 枚目以降は区別しない）。
/// Mode は選択肢の番号ごとに別の種類（3 番目以降は同じ種類）。
pub fn encode_action_pointer(s: &GameState, p: PlayerIndex, a: &Action) -> Option<(u8, u8, u8)> {
    let me = &s.players[p];
    let opp = &s.players[opponent(p)];
    let my_board_off = 1usize;
    let opp_board_off = my_board_off + me.board.len();
    let hand_off = opp_board_off + opp.board.len();

    let clamp_tok = |idx: usize| -> u8 {
        if idx < MAX_TOKENS {
            idx as u8
        } else {
            0
        }
    };
    let find_my_board = |iid: Iid| -> u8 {
        me.board
            .iter()
            .position(|c| c.iid == iid)
            .map_or(0, |i| clamp_tok(my_board_off + i))
    };
    let find_opp_board = |iid: Iid| -> u8 {
        opp.board
            .iter()
            .position(|c| c.iid == iid)
            .map_or(0, |i| clamp_tok(opp_board_off + i))
    };
    let find_hand = |iid: Iid| -> u8 {
        me.hand
            .iter()
            .position(|c| c.iid == iid)
            .map_or(0, |i| clamp_tok(hand_off + i))
    };
    // 選択待ちの候補は場（自分・相手）か手札のカード。どこにも無ければ Global（0）
    let find_any = |iid: Iid| -> u8 {
        [find_my_board(iid), find_opp_board(iid), find_hand(iid)]
            .into_iter()
            .find(|&t| t != 0)
            .unwrap_or(0)
    };

    match a {
        Action::EndTurn => Some((0, 0, 0)),
        Action::Play(iid) => Some((1, find_hand(*iid), 0)),
        Action::Attack { attacker, target } => Some((
            2,
            find_my_board(*attacker),
            target.map_or(0, find_opp_board),
        )),
        Action::Evolve(iid) => Some((3, find_my_board(*iid), 0)),
        Action::SuperEvolve(iid) => Some((4, find_my_board(*iid), 0)),
        Action::Act(iid) => Some((5, find_my_board(*iid), 0)),
        Action::Fuse { host, materials } => Some((
            6,
            find_hand(*host),
            materials.first().map_or(0, |&m| find_hand(m)),
        )),
        Action::ExtraPp => Some((7, 0, 0)),
        Action::Choose(iids) => Some((
            ACTION_CHOOSE,
            iids.first().map_or(0, |&i| find_any(i)),
            iids.get(1).map_or(0, |&i| find_any(i)),
        )),
        Action::Mode(k) => Some((ACTION_MODE + (*k).min(3) as u8, 0, 0)),
        Action::Mulligan { .. } => None,
    }
}
