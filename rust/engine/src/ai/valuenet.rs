//! 学習した評価の補正（src/ai/valueNet.ts の encodeState・forwardValueNet・valueNetExtraEval）。

use super::aidata::{ai_data, RawValueNet, RawValueNetBoard};
use crate::data::{data, Ability, CardType, Kw, AMBUSH, BANE, BARRIER, KEYWORD_NAMES, WARD};
use crate::state::*;
use crate::state_json::ability_json_texts;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;

/// カード・クレストごとの入力の種類。モデルはこの並びの部分列を持つ（足す前のモデルも読める）。
/// 後ろの 4 つは場のフォロワーの攻撃力・体力（カードごとの合計を 5 で割る）。カードの枚数だけでは、
/// バフを受けたナイトと素のナイトを区別できない（docs/ai-notes.md「補正の入力に攻撃力・体力を足す」）。
/// "oppPlayed" は相手がこのバトル中に手札からプレイしたカード（公開情報。スペルも含む。ローテーションの試合だけ記録がある）。
/// 相手のデッキの型を、場と墓地に残らないカードからも読めるようにする（2026-12-13）
pub const ZONES: [&str; 18] = [
    "myHand",
    "myHandBoost",
    "myBoard",
    "myBoardCountdown",
    "myBoardEvolved",
    "myCrest",
    "oppBoard",
    "oppBoardEvolved",
    "oppCrest",
    "oppHandRevealed",
    "myBoardAtk",
    "myBoardDef",
    "oppBoardAtk",
    "oppBoardDef",
    "myDeck",
    "oppGrave",
    "myGrave",
    "oppPlayed",
];
/// 数値の入力（ZONES と同じく、モデルはこの並びの部分列を持つ）。
/// "after" より後ろは場のフォロワーの合計とキーワードを持つ数（同上）。
/// "imagined" は、探索が相手のターンを読んだ後の想像の局面か（ValuePhase::Imagined。docs/ai-notes.md「読みの中の相手のずれを学習で直す」）。
/// その後ろはローテーションで足した、このバトル中の記録（連携の数・進化した回数・信仰・プレイしたカードのコストの種類の数。スターターの対戦では 0）。
/// "myMaxHp" より後ろ（N_STATE_SCALARS 個）は、それまで評価が見ていなかった状態（2026-12-11。state_scalars）
pub const SCALARS: [&str; 68] = [
    "myHp",
    "oppHp",
    "myMaxPp",
    "oppMaxPp",
    "myTurn",
    "oppTurn",
    "myPp",
    "myEp",
    "mySep",
    "oppEp",
    "oppSep",
    "myExtraPp",
    "oppExtraPp",
    "myHandSize",
    "oppHandSize",
    "myDeck",
    "oppDeck",
    "myGraveyard",
    "oppGraveyard",
    "after",
    "first",
    "myAtkSum",
    "myDefSum",
    "oppAtkSum",
    "oppDefSum",
    "myWard",
    "oppWard",
    "myBane",
    "oppBane",
    "myBarrier",
    "oppBarrier",
    "myAmbush",
    "oppAmbush",
    "imagined",
    "myLink",
    "oppLink",
    "myEvolved",
    "oppEvolved",
    "myFaith",
    "oppFaith",
    "myCosts",
    "oppCosts",
    "myMaxHp",
    "oppMaxHp",
    "myCombo",
    "myDeckBuffAtk",
    "myDeckBuffDef",
    "myHandCostCut",
    "myHandBuffAtk",
    "myHandBuffDef",
    "myHandGauge",
    "myEvidence",
    "oppEvidence",
    "mySilenced",
    "oppSilenced",
    "myNoAttack",
    "oppNoAttack",
    "myDamageCap",
    "oppDamageCap",
    "myDamageCapTo",
    "oppDamageCapTo",
    "myDamagePlus",
    "oppDamagePlus",
    "oppHandBuffAtk",
    "oppHandBuffDef",
    "oppHandCostCut",
    "oppDeckBuffAtk",
    "oppDeckBuffDef",
];

/// SCALARS の末尾の、state_scalars で作る入力の数
pub const N_STATE_SCALARS: usize = 26;

/// それまで評価が見ていなかった状態（SCALARS の "myMaxHp" から後ろ、同じ並び）。
/// 相手の手札・山札の中身・状態（伏せた情報）は使わない。相手の分は公開された変更の記録（PublicMod）から作る
pub fn state_scalars(me: &PlayerState, opp: &PlayerState) -> [f64; N_STATE_SCALARS] {
    let b = |x: bool| if x { 1.0 } else { 0.0 };
    // 山札のフォロワー 1 枚あたりのバフ（ダストデイズのクレスト等。deck_kept に入る）
    let deck_followers = me
        .deck
        .iter()
        .filter(|r| card(r.card).ctype == CardType::Follower)
        .count();
    let (mut deck_atk, mut deck_def) = (0.0, 0.0);
    for h in me
        .deck_kept
        .iter()
        .filter(|h| card(h.card).ctype == CardType::Follower)
    {
        deck_atk += h.attack_mod as f64;
        deck_def += h.defense_mod as f64;
    }
    let per = |x: f64| {
        if deck_followers == 0 {
            0.0
        } else {
            x / deck_followers as f64 / 5.0
        }
    };
    // 手札のコストの変化（元のコスト − 今のコスト。下がれば正）とバフ・奥義ゲージ
    let (mut cost_cut, mut hand_atk, mut hand_def, mut gauge) = (0.0, 0.0, 0.0, 0.0);
    for h in &me.hand {
        cost_cut += (card(h.card).cost - hand_cost(h)) as f64;
        hand_atk += h.attack_mod as f64;
        hand_def += h.defense_mod as f64;
        gauge += h.ext.gauge_evolves as f64;
    }
    let evidence = |pl: &PlayerState| {
        pl.board
            .iter()
            .map(|c| c.evidence.unwrap_or(0))
            .sum::<i32>() as f64
            / 3.0
    };
    // 能力すべてか【ラストワード】を失った場のカードの数
    let silenced = |pl: &PlayerState| {
        pl.board
            .iter()
            .filter(|c| c.ext.silenced || c.ext.lost_last_words)
            .count() as f64
            / 2.0
    };
    // ずっと攻撃できないフォロワーの数（ターン終了までのものは、評価する時点では切れるので数えない）
    let no_attack = |pl: &PlayerState| {
        pl.board
            .iter()
            .filter(|c| c.is_follower && c.ext.no_attack)
            .count() as f64
            / 2.0
    };
    // リーダーの受けるダメージの上限（あるか、上限の値）と加算
    let cap = |pl: &PlayerState| b(pl.ext.leader_cap.is_some());
    let cap_to = |pl: &PlayerState| pl.ext.leader_cap.map_or(0.0, |(_, to, _)| to as f64 / 5.0);
    // 相手の伏せた手札・山札の各カードに公開された変更の合計（条件は見ない。「条件に合えばこれだけ変わった」の上限）
    let opp_public = |iid: Iid| {
        let (mut atk, mut def, mut cut) = (0.0, 0.0, 0.0);
        for m in opp.public_mods.iter() {
            if m.iids.binary_search(&iid).is_err() {
                continue;
            }
            match m.op {
                PublicOp::Buff { attack, defense } => {
                    atk += attack as f64;
                    def += defense as f64;
                }
                PublicOp::Cost {
                    amount,
                    temp: false,
                } => cut -= amount as f64,
                _ => {}
            }
        }
        (atk, def, cut)
    };
    let (mut oh_atk, mut oh_def, mut oh_cut) = (0.0, 0.0, 0.0);
    if !opp.public_mods.is_empty() {
        for h in &opp.hand {
            let (a, d, c) = opp_public(h.iid);
            oh_atk += a;
            oh_def += d;
            oh_cut += c;
        }
    }
    // 相手の山札は 1 枚あたり
    let (mut od_atk, mut od_def) = (0.0, 0.0);
    if !opp.public_mods.is_empty() && !opp.deck.is_empty() {
        for r in &opp.deck {
            let (a, d, _) = opp_public(r.iid);
            od_atk += a;
            od_def += d;
        }
        od_atk /= opp.deck.len() as f64;
        od_def /= opp.deck.len() as f64;
    }
    [
        me.leader_max_hp as f64 / 20.0,
        opp.leader_max_hp as f64 / 20.0,
        me.combo as f64 / 5.0,
        per(deck_atk),
        per(deck_def),
        cost_cut / 5.0,
        hand_atk / 5.0,
        hand_def / 5.0,
        gauge / 5.0,
        evidence(me),
        evidence(opp),
        silenced(me),
        silenced(opp),
        no_attack(me),
        no_attack(opp),
        cap(me),
        cap(opp),
        cap_to(me),
        cap_to(opp),
        me.ext.leader_plus as f64 / 3.0,
        opp.ext.leader_plus as f64 / 3.0,
        oh_atk / 5.0,
        oh_def / 5.0,
        oh_cut / 5.0,
        od_atk / 5.0,
        od_def / 5.0,
    ]
}

/// 場のカード 1 枚ごとの数値の入力（場のカードのネットワーク。valueNet.ts の BOARD_FEATURES。モデルはこの並びの部分列を持つ）。
/// 値は自己対戦の書き出しの "b"（td.rs の write_board_card）から valueNet.ts の boardCardInput で作るものと同じ。
/// 9 つのキーワードは KEYWORD_NAMES の順。"silenced" より後ろは 2026-12-11 に足した、それまで見ていなかった状態
pub const BOARD_FEATURES: [&str; 26] = [
    "follower",
    "atk",
    "def",
    "damage",
    "evolved",
    "superEvolved",
    "ward",
    "storm",
    "rush",
    "bane",
    "drain",
    "ambush",
    "intimidate",
    "barrier",
    "aura",
    "extraAttacks",
    "cannotAttack",
    "countdown",
    "sigils",
    "silenced",
    "lostLastWords",
    "crystal",
    "noAttack",
    "evidence",
    "cycle",
    "usedOptions",
];

/// 場のカード 1 枚の、それまで評価が見ていなかった状態（BOARD_FEATURES の "silenced" から後ろ、同じ並び。
/// Entity Transformer のトークンの特徴にも同じ値を入れる）
pub fn board_state_features(c: &OnBoard) -> [f32; 7] {
    let b = |x: bool| if x { 1.0f32 } else { 0.0f32 };
    [
        b(c.ext.silenced),
        b(c.ext.lost_last_words),
        b(c.ext.crystal),
        b(c.is_follower && c.ext.no_attack),
        c.evidence.unwrap_or(0) as f32 / 3.0,
        c.ext.cycle as f32 / 3.0,
        c.ext.used_options.count_ones() as f32 / 3.0,
    ]
}
/// BOARD_FEATURES の最初のキーワード（ward）の位置
const BOARD_KEYWORD0: usize = 6;

/// names が all の部分列（順番を保つ）なら、all の各項目のモデルでの添字（無ければ None）
fn subsequence_slots<const N: usize>(
    names: &[String],
    all: &[&str; N],
) -> Option<[Option<usize>; N]> {
    let mut slots = [None; N];
    let mut j = 0;
    for (k, n) in names.iter().enumerate() {
        while j < N && all[j] != n {
            j += 1;
        }
        if j == N {
            return None;
        }
        slots[j] = Some(k);
        j += 1;
    }
    Some(slots)
}

/// 評価する局面の種類
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ValuePhase {
    /// 自分のターン末
    End,
    /// 自分のターンの最初（自己対戦で相手が実際に打った後）
    After,
    /// 探索が相手のターンを読んだ後の、自分のターンの最初の想像の局面。入力は After に "imagined" を足したもの
    /// （"imagined" の無いモデルでは After と同じ）
    Imagined,
}

/// 学習した評価の補正のモデル（valueNet.ts の CompiledValueNet）
pub struct ValueNet {
    /// vocab の添字（カード・クレストの添字ごと。vocab に無ければ None）
    vocab_card: Vec<Option<usize>>,
    vocab_crest: Vec<Option<usize>>,
    vocab_len: usize,
    /// ZONES・SCALARS の各項目の、モデルの入力での添字（モデルに無い項目は None）
    zone_slot: [Option<usize>; ZONES.len()],
    scalar_slot: [Option<usize>; SCALARS.len()],
    n_zones: usize,
    hidden: usize,
    w1: Vec<f32>,
    b1: Vec<f32>,
    /// 最初の隠れ層の後に足す隠れ層（重み・バイアス）
    layers: Vec<(Vec<f32>, Vec<f32>)>,
    w2: Vec<f32>,
    b2: f32,
    a: f64,
    c: f64,
    /// 出発点の評価の重み（SEARCH_WEIGHTS のうち変える項目）
    pub base_weights: serde_json::Map<String, serde_json::Value>,
    /// 補正の最初の層の入力のうち、局面から作る入力（encode）の数。場のカードのネットワークの出力はこの後ろに入る
    n_base: usize,
    board: Option<BoardNet>,
    /// あれば f32 化（2026-12-11）より前の f64 の計算で評価する（load_exact。凍結した相手の手を変えないため）
    exact: Option<Box<ExactWeights>>,
}

/// f32 化より前の計算に使う f64 の重み（場のカードのネットワークの無いモデルだけ）
struct ExactWeights {
    w1: Vec<f64>,
    b1: Vec<f64>,
    layers: Vec<(Vec<f64>, Vec<f64>)>,
    w2: Vec<f64>,
    b2: f64,
}

/// 場のカードのネットワーク（valueNet.ts の CompiledBoard）。場のカード 1 枚ずつを同じ層に通し、最後の層の値（ReLU の後）を
/// 自分の場・相手の場ごとに足して、補正の最初の層の入力の末尾（自分の K 個、相手の K 個）に入れる
struct BoardNet {
    /// BOARD_FEATURES の各項目の、モデルの features での添字
    feature_slot: [Option<usize>; BOARD_FEATURES.len()],
    /// 能力のアドレス → grants での添字
    grant_slot: HashMap<usize, usize>,
    n_grants: usize,
    /// 層（重み・バイアス）。最初の層の入力は vocab のカード・grants・features の順
    layers: Vec<(Vec<f32>, Vec<f32>)>,
    /// 最後の層の大きさ
    out: usize,
}

impl BoardNet {
    fn new(raw: RawValueNetBoard, vocab_len: usize) -> Result<BoardNet, String> {
        let Some(feature_slot) = subsequence_slots(&raw.features, &BOARD_FEATURES) else {
            return Err("ValueNetModel の board.features の並びが今のコードと違います".into());
        };
        let mut last = vocab_len + raw.grants.len() + raw.features.len();
        let mut ok = !raw.layers.is_empty();
        for l in &raw.layers {
            ok &= !l.b.is_empty() && l.w.len() == last * l.b.len();
            last = l.b.len();
        }
        if !ok {
            return Err("ValueNetModel の board の重みの大きさが合いません".into());
        }
        let mut grant_slot = HashMap::new();
        for (a, text) in ability_json_texts() {
            if let Some(k) = raw.grants.iter().position(|g| *g == text) {
                grant_slot.insert(a, k);
            }
        }
        Ok(BoardNet {
            feature_slot,
            grant_slot,
            n_grants: raw.grants.len(),
            layers: raw
                .layers
                .into_iter()
                .map(|l| {
                    (
                        l.w.into_iter().map(|x| x as f32).collect(),
                        l.b.into_iter().map(|x| x as f32).collect(),
                    )
                })
                .collect(),
            out: last,
        })
    }

    /// 場のカード 1 枚の入力（疎。valueNet.ts の boardCardInput）
    fn card_input(&self, net: &ValueNet, c: &OnBoard, out: &mut Vec<(usize, f32)>) {
        out.clear();
        let v = net.vocab_len;
        if let Some(k) = net.vocab_card[c.card as usize] {
            out.push((k, 1.0));
        }
        for &a in &c.granted {
            if let Some(&g) = self.grant_slot.get(&(a as *const Ability as usize)) {
                out.push((v + g, 1.0));
            }
        }
        let mut f = [0.0f32; BOARD_FEATURES.len()];
        let b = |x: bool| if x { 1.0f32 } else { 0.0f32 };
        if c.is_follower {
            let atk = c.attack_value();
            f[0] = 1.0;
            f[1] = atk as f32 / 5.0;
            f[2] = c.defense as f32 / 5.0;
            f[3] = (c.max_defense - c.defense) as f32 / 5.0;
            f[4] = b(c.evolve == Evolve::Evolved);
            f[5] = b(c.evolve == Evolve::SuperEvolved);
            f[15] = (c.max_attacks - 1) as f32;
            f[16] = b(c.cannot_attack_until.is_some());
        } else {
            f[17] = c.countdown.unwrap_or(0) as f32 / 3.0;
            f[18] = c.sigils.unwrap_or(0) as f32 / 3.0;
        }
        f[19..26].copy_from_slice(&board_state_features(c));
        for (i, slot) in f[BOARD_KEYWORD0..BOARD_KEYWORD0 + KEYWORD_NAMES.len()]
            .iter_mut()
            .enumerate()
        {
            *slot = b(c.has_keyword(Kw::one(i as u16)));
        }
        let base = v + self.n_grants;
        for (j, &x) in f.iter().enumerate() {
            if let Some(k) = self.feature_slot[j] {
                if x != 0.0 {
                    out.push((base + k, x));
                }
            }
        }
    }

    /// 自分（p）と相手の場のカードを層に通して足した値（sums[0..K] が自分、sums[K..2K] が相手）
    fn sums(&self, net: &ValueNet, s: &GameState, p: PlayerIndex, buf: &mut BoardBuf) {
        let k = self.out;
        buf.sums.clear();
        buf.sums.resize(2 * k, 0.0);
        for (side, pl) in [p, opponent(p)].into_iter().enumerate() {
            for c in &s.players[pl].board {
                self.card_input(net, c, &mut buf.input);
                let (w0, b0) = &self.layers[0];
                let m = b0.len();
                buf.h.clear();
                buf.h.extend_from_slice(b0);
                for &(i, x) in &buf.input {
                    for (hj, &r) in buf.h[..m].iter_mut().zip(&w0[i * m..i * m + m]) {
                        *hj += x * r;
                    }
                }
                relu(&mut buf.h);
                for (w, b) in &self.layers[1..] {
                    let m = b.len();
                    buf.h2.clear();
                    buf.h2.extend_from_slice(b);
                    for (i, &x) in buf.h.iter().enumerate() {
                        if x == 0.0 {
                            continue;
                        }
                        for (oj, &r) in buf.h2[..m].iter_mut().zip(&w[i * m..i * m + m]) {
                            *oj += x * r;
                        }
                    }
                    relu(&mut buf.h2);
                    std::mem::swap(&mut buf.h, &mut buf.h2);
                }
                for (t, &x) in buf.sums[side * k..side * k + k].iter_mut().zip(&buf.h) {
                    *t += x;
                }
            }
        }
    }
}

fn relu(h: &mut [f32]) {
    for x in h.iter_mut() {
        if *x < 0.0 {
            *x = 0.0;
        }
    }
}

/// 場のカードのネットワークの計算に使う場所
#[derive(Default)]
struct BoardBuf {
    input: Vec<(usize, f32)>,
    h: Vec<f32>,
    h2: Vec<f32>,
    sums: Vec<f32>,
}

impl ValueNet {
    /// モデルを確かめて使える形にする（parseValueNetModel・compileValueNet）
    pub fn new(raw: RawValueNet) -> Result<ValueNet, String> {
        if raw.kind != "td-value-net" || raw.version != 1 {
            return Err("ValueNetModel の kind・version が違います".into());
        }
        let (Some(zone_slot), Some(scalar_slot)) = (
            subsequence_slots(&raw.zones, &ZONES),
            subsequence_slots(&raw.scalars, &SCALARS),
        ) else {
            return Err("ValueNetModel の入力の並びが今のコードと違います".into());
        };
        let n_base = raw.zones.len() * raw.vocab.len() + raw.scalars.len();
        let board = match raw.board {
            Some(b) => Some(BoardNet::new(b, raw.vocab.len())?),
            None => None,
        };
        let n = n_base + board.as_ref().map_or(0, |b| 2 * b.out);
        let mut last = raw.hidden;
        let mut layers_ok = true;
        for l in &raw.layers {
            layers_ok &= !l.b.is_empty() && l.w.len() == last * l.b.len();
            last = l.b.len();
        }
        if raw.w1.len() != n * raw.hidden
            || raw.b1.len() != raw.hidden
            || !layers_ok
            || raw.w2.len() != last
        {
            return Err("ValueNetModel の重みの大きさが合いません".into());
        }
        let d = data();
        let mut vocab_card = vec![None; d.cards.len()];
        let mut vocab_crest = vec![None; d.crests.len()];
        // TypeScript 版は vocab の ID → 添字の Map（同じ ID が 2 つあれば後のもの）
        for (k, id) in raw.vocab.iter().enumerate() {
            if let Some(c) = id.strip_prefix("crest:") {
                if let Some(n) = d.crests.iter().position(|x| x.id == c) {
                    vocab_crest[n] = Some(k);
                }
            } else if let Some(&c) = d.card_by_id.get(id) {
                vocab_card[c as usize] = Some(k);
            }
        }
        Ok(ValueNet {
            vocab_card,
            vocab_crest,
            vocab_len: raw.vocab.len(),
            zone_slot,
            scalar_slot,
            n_zones: raw.zones.len(),
            hidden: raw.hidden,
            w1: raw.w1.into_iter().map(|x| x as f32).collect(),
            b1: raw.b1.into_iter().map(|x| x as f32).collect(),
            layers: raw
                .layers
                .into_iter()
                .map(|l| {
                    (
                        l.w.into_iter().map(|x| x as f32).collect(),
                        l.b.into_iter().map(|x| x as f32).collect(),
                    )
                })
                .collect(),
            w2: raw.w2.into_iter().map(|x| x as f32).collect(),
            b2: raw.b2 as f32,
            a: raw.a,
            c: raw.c,
            base_weights: raw.base_weights,
            n_base,
            board,
            exact: None,
        })
    }

    /// new と同じだが、評価は f32 化より前の f64 の計算で行う（強い相手の物差しなど、凍結した相手用）
    pub fn new_exact(raw: RawValueNet) -> Result<ValueNet, String> {
        if raw.board.is_some() {
            return Err("f64 の計算は場のカードのネットワークの無いモデルだけです".into());
        }
        let exact = ExactWeights {
            w1: raw.w1.clone(),
            b1: raw.b1.clone(),
            layers: raw
                .layers
                .iter()
                .map(|l| (l.w.clone(), l.b.clone()))
                .collect(),
            w2: raw.w2.clone(),
            b2: raw.b2,
        };
        let mut net = ValueNet::new(raw)?;
        net.exact = Some(Box::new(exact));
        Ok(net)
    }

    /// JSON のモデルを f64 の計算で使う形で読む（new_exact）
    pub fn load_exact(path: &str) -> Result<ValueNet, String> {
        let text =
            std::fs::read_to_string(path).map_err(|e| format!("{path} を読めません: {e}"))?;
        let raw: RawValueNet = serde_json::from_str(&text)
            .map_err(|e| format!("{path} は ValueNetModel ではありません: {e}"))?;
        ValueNet::new_exact(raw)
    }

    /// ファイル（npm run td / td_train_gpu.py が書き出す .json または .vnbin モデル）から読む
    pub fn load(path: &str) -> Result<ValueNet, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("{path} を読めません: {e}"))?;
        ValueNet::from_bytes(&bytes, path)
    }

    /// 読み込み済みのファイルの中身（.json または .vnbin）から作る。path はエラーの表示にだけ使う
    pub fn from_bytes(bytes: &[u8], path: &str) -> Result<ValueNet, String> {
        if bytes.starts_with(VNBIN_MAGIC) {
            return ValueNet::from_vnbin(bytes).map_err(|e| format!("{path}: {e}"));
        }
        let raw: RawValueNet = serde_json::from_slice(bytes)
            .map_err(|e| format!("{path} は ValueNetModel ではありません: {e}"))?;
        ValueNet::new(raw)
    }

    /// バイナリ形式（.vnbin、SVWB_VN1）から直接 f32 として読み込む
    pub fn from_vnbin(bytes: &[u8]) -> Result<ValueNet, String> {
        if bytes.len() < 16 || !bytes.starts_with(VNBIN_MAGIC) {
            return Err("VNBIN のヘッダが不正です".into());
        }
        let dtype = bytes[8];
        if dtype != 1 && dtype != 2 {
            return Err(format!("VNBIN の dtype が未対応です: {dtype}"));
        }
        let meta_len = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
        let payload_start = 16usize
            .checked_add(meta_len)
            .ok_or_else(|| "VNBIN のメタデータ長が不正です".to_string())?;
        if bytes.len() < payload_start {
            return Err("VNBIN のメタデータが途中で切れています".into());
        }
        let meta: VnBinMeta = serde_json::from_slice(&bytes[16..payload_start])
            .map_err(|e| format!("VNBIN のメタデータ JSON が不正です: {e}"))?;
        if meta.kind != "td-value-net" || meta.version != 1 {
            return Err("ValueNetModel の kind・version が違います".into());
        }
        let (Some(zone_slot), Some(scalar_slot)) = (
            subsequence_slots(&meta.zones, &ZONES),
            subsequence_slots(&meta.scalars, &SCALARS),
        ) else {
            return Err("ValueNetModel の入力の並びが今のコードと違います".into());
        };
        let n_base = meta.zones.len() * meta.vocab.len() + meta.scalars.len();
        let mut cursor = &bytes[payload_start..];
        let w1 = read_vnbin_vec(&mut cursor, n_base * meta.hidden, dtype)?;
        let b1 = read_vnbin_vec(&mut cursor, meta.hidden, dtype)?;
        let mut layers = Vec::with_capacity(meta.layer_sizes.len());
        let mut prev = meta.hidden;
        for &m in &meta.layer_sizes {
            let w = read_vnbin_vec(&mut cursor, prev * m, dtype)?;
            let b = read_vnbin_vec(&mut cursor, m, dtype)?;
            layers.push((w, b));
            prev = m;
        }
        let w2 = read_vnbin_vec(&mut cursor, prev, dtype)?;
        if !cursor.is_empty() {
            return Err(format!(
                "VNBIN の末尾に余分なデータがあります ({} bytes)",
                cursor.len()
            ));
        }
        let d = data();
        let mut vocab_card = vec![None; d.cards.len()];
        let mut vocab_crest = vec![None; d.crests.len()];
        for (k, id) in meta.vocab.iter().enumerate() {
            if let Some(c) = id.strip_prefix("crest:") {
                if let Some(n) = d.crests.iter().position(|x| x.id == c) {
                    vocab_crest[n] = Some(k);
                }
            } else if let Some(&c) = d.card_by_id.get(id) {
                vocab_card[c as usize] = Some(k);
            }
        }
        Ok(ValueNet {
            vocab_card,
            vocab_crest,
            vocab_len: meta.vocab.len(),
            zone_slot,
            scalar_slot,
            n_zones: meta.zones.len(),
            hidden: meta.hidden,
            w1,
            b1,
            layers,
            w2,
            b2: meta.b2 as f32,
            a: meta.a,
            c: meta.c,
            base_weights: meta.base_weights,
            n_base,
            board: None,
            exact: None,
        })
    }

    /// 数値の入力 name（SCALARS の 1 つ）を持つか
    pub fn has_scalar(&self, name: &str) -> bool {
        SCALARS
            .iter()
            .position(|x| *x == name)
            .is_some_and(|j| self.scalar_slot[j].is_some())
    }

    /// 補正が 0 のモデル（出力の重み・バイアスがすべて 0）
    pub fn is_zero(&self) -> bool {
        self.w2.iter().all(|&x| x == 0.0) && self.b2 == 0.0 && self.c == 0.0
    }

    /// カードの vocab 添字（vocab に無ければ None）
    pub fn card_vocab_idx(&self, c: crate::data::CardIdx) -> Option<usize> {
        self.vocab_card[c as usize]
    }

    /// 入力（encodeState。添字と値を、最初に現れた順に）。場のカードのネットワークの出力（入力の末尾）は含まない
    /// （自己対戦の書き出しの "x"。学習が "b" から作る）
    pub fn encode(&self, s: &GameState, p: PlayerIndex, phase: ValuePhase) -> Vec<(usize, f64)> {
        let mut acc = Acc(Vec::new());
        encode_into(self, s, p, phase, |i, x| acc.add(i, x));
        acc.0
    }

    /// 探索の extraEval（評価の点数の単位の補正。valueNetExtraEval）
    pub fn eval(&self, s: &GameState, p: PlayerIndex, phase: ValuePhase) -> f64 {
        if s.phase == Phase::Ended {
            return 0.0;
        }
        if let Some(e) = &self.exact {
            return self.eval_exact(e, s, p, phase);
        }
        let hn = self.hidden;
        BUF.with(|buf| {
            let (h, h2) = &mut *buf.borrow_mut();
            h.clear();
            h.extend_from_slice(&self.b1);
            let w1 = &self.w1;
            // エンコードしながら第 1 層アキュムレータへ直接加算（Acc の線形探索・中間アロケーションを排除）
            encode_into(self, s, p, phase, |i, x| {
                let xf = x as f32;
                let row = &w1[i * hn..i * hn + hn];
                for (hj, &r) in h[..hn].iter_mut().zip(row) {
                    *hj += xf * r;
                }
            });
            // 場のカードのネットワークの出力（入力の末尾）
            if let Some(board) = &self.board {
                BOARD_BUF.with(|bb| {
                    let bb = &mut *bb.borrow_mut();
                    board.sums(self, s, p, bb);
                    for (t, &x) in bb.sums.iter().enumerate() {
                        if x == 0.0 {
                            continue;
                        }
                        let i = self.n_base + t;
                        let row = &w1[i * hn..i * hn + hn];
                        for (hj, &r) in h[..hn].iter_mut().zip(row) {
                            *hj += x * r;
                        }
                    }
                });
            }
            relu(h);
            // 足した隠れ層（valueNet.ts の forwardRest と同じ順で足す）
            for (w, b) in &self.layers {
                let m = b.len();
                h2.clear();
                h2.extend_from_slice(b);
                for (i, &x) in h.iter().enumerate() {
                    if x == 0.0 {
                        continue;
                    }
                    let row = &w[i * m..i * m + m];
                    for (oj, &r) in h2[..m].iter_mut().zip(row) {
                        *oj += x * r;
                    }
                }
                relu(h2);
                std::mem::swap(h, h2);
            }
            let mut z = self.b2;
            for (&hj, &w2) in h.iter().zip(&self.w2) {
                z += hj * w2;
            }
            (self.c + z as f64) / self.a
        })
    }

    /// f32 化より前の eval（f64。入力を Acc でまとめてから足す順も同じ）。凍結した相手の手を変えないため、計算の順番を変えない
    fn eval_exact(
        &self,
        e: &ExactWeights,
        s: &GameState,
        p: PlayerIndex,
        phase: ValuePhase,
    ) -> f64 {
        let hn = self.hidden;
        EXACT_BUF.with(|buf| {
            let (acc, h, h2) = &mut *buf.borrow_mut();
            acc.0.clear();
            encode_into(self, s, p, phase, |i, x| acc.add(i, x));
            h.clear();
            h.extend_from_slice(&e.b1);
            for &(i, x) in &acc.0 {
                let row = &e.w1[i * hn..i * hn + hn];
                for (hj, &r) in h.iter_mut().zip(row) {
                    *hj += x * r;
                }
            }
            for hj in h.iter_mut() {
                if *hj < 0.0 {
                    *hj = 0.0;
                }
            }
            for (w, b) in &e.layers {
                let m = b.len();
                h2.clear();
                h2.extend_from_slice(b);
                for (i, &x) in h.iter().enumerate() {
                    if x == 0.0 {
                        continue;
                    }
                    for (oj, &r) in h2.iter_mut().zip(&w[i * m..i * m + m]) {
                        *oj += x * r;
                    }
                }
                for oj in h2.iter_mut() {
                    if *oj < 0.0 {
                        *oj = 0.0;
                    }
                }
                std::mem::swap(h, h2);
            }
            let mut z = e.b2;
            for (&hj, &w2) in h.iter().zip(&e.w2) {
                z += hj * w2;
            }
            (self.c + z) / self.a
        })
    }
}

/// 探索 AI の既定の補正（data/value-net.json）
pub fn default_value_net() -> &'static ValueNet {
    static NET: OnceLock<ValueNet> = OnceLock::new();
    NET.get_or_init(|| {
        let net = ValueNet::new(ai_data().value_net.clone()).expect("data/value-net.json");
        assert!(
            net.base_weights.is_empty(),
            "data/value-net.json は baseWeights なしのモデルの想定です"
        );
        net
    })
}

/// ローテーションの試合の補正（data/value-net-rotation.json。2026-12-13 から r1-m1b）。ネイティブの svwb は埋め込んだものを使う。
/// ブラウザ用の WASM には大きさのため埋め込まず（約 9 → 21 MB になる）、使う側が set_rotation_value_net で渡す（Node は src/engine/wasm.ts）
static ROTATION_NET: OnceLock<ValueNet> = OnceLock::new();

fn rotation_net_from(json: &str) -> Result<ValueNet, String> {
    let raw: RawValueNet =
        serde_json::from_str(json).map_err(|e| format!("ローテーションの補正を読めません: {e}"))?;
    let net = ValueNet::new(raw)?;
    if !net.base_weights.is_empty() {
        return Err("ローテーションの補正は baseWeights なしのモデルの想定です".into());
    }
    Ok(net)
}

/// ローテーションの試合の補正を JSON から設定する（WASM 用。設定済みなら誤り）
pub fn set_rotation_value_net(json: &str) -> Result<(), String> {
    ROTATION_NET
        .set(rotation_net_from(json)?)
        .map_err(|_| "ローテーションの補正はもう設定されています".into())
}

/// ローテーションの試合の補正（WASM で渡されていなければ None）
pub fn rotation_value_net() -> Option<&'static ValueNet> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        Some(ROTATION_NET.get_or_init(|| {
            rotation_net_from(include_str!("../../data/value-net-rotation.json"))
                .expect("data/value-net-rotation.json")
        }))
    }
    #[cfg(target_arch = "wasm32")]
    {
        ROTATION_NET.get()
    }
}

/// 疎な入力（添字と値。TypeScript 版の Map と同じく、最初に現れた順）
struct Acc(Vec<(usize, f64)>);

impl Acc {
    #[inline]
    fn add(&mut self, i: usize, v: f64) {
        match self.0.iter_mut().find(|(k, _)| *k == i) {
            Some(e) => e.1 += v,
            None => self.0.push((i, v)),
        }
    }
}

fn encode_into<F: FnMut(usize, f64)>(
    net: &ValueNet,
    s: &GameState,
    p: PlayerIndex,
    phase: ValuePhase,
    mut emit: F,
) {
    let v = net.vocab_len;
    let card_k = |c: crate::data::CardIdx| net.vocab_card[c as usize];
    let mut add = |zone: usize, k: Option<usize>, x: f64| {
        if let (Some(z), Some(k)) = (net.zone_slot[zone], k) {
            if x != 0.0 {
                emit(z * v + k, x);
            }
        }
    };
    let me = &s.players[p];
    let opp = &s.players[opponent(p)];
    for h in &me.hand {
        add(0, card_k(h.card), 1.0);
        add(1, card_k(h.card), h.boosts.min(10) as f64 / 5.0);
    }
    for c in &me.board {
        add(2, card_k(c.card), 1.0);
        if !c.is_follower {
            if let Some(cd) = c.countdown {
                add(3, card_k(c.card), cd as f64 / 3.0);
            }
        }
        if c.is_follower && c.evolve != Evolve::None {
            add(4, card_k(c.card), 1.0);
        }
    }
    for c in &me.crests {
        add(5, net.vocab_crest[c.crest as usize], 1.0);
    }
    for c in &opp.board {
        add(6, card_k(c.card), 1.0);
        if c.is_follower && c.evolve != Evolve::None {
            add(7, card_k(c.card), 1.0);
        }
    }
    for c in &opp.crests {
        add(8, net.vocab_crest[c.crest as usize], 1.0);
    }
    for h in &opp.hand {
        if h.revealed {
            add(9, card_k(h.card), 1.0);
        }
    }
    // 場のフォロワーの攻撃力・体力と、キーワードを持つ数（自分・相手）
    let mut sums = [[0.0f64; 6]; 2];
    for (side, pl) in [me, opp].into_iter().enumerate() {
        for c in pl.board.iter().filter(|c| c.is_follower) {
            let atk = c.attack_value() as f64 / 5.0;
            let def = c.defense.max(0) as f64 / 5.0;
            add(10 + 2 * side, card_k(c.card), atk);
            add(11 + 2 * side, card_k(c.card), def);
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
    // 自分の残り山札（既知情報）と、相手・自分の破壊されたフォロワー・アミュレット（公開情報）。
    // そのゾーンを持たないモデル（14 ゾーン）では評価のたびに山札・墓地を回さない
    if net.zone_slot[14].is_some() {
        for c in &me.deck {
            add(14, card_k(c.card), 1.0 / 3.0);
        }
    }
    if net.zone_slot[15].is_some() {
        for &c in opp
            .graveyard_followers
            .iter()
            .chain(opp.destroyed_amulets.iter())
        {
            add(15, card_k(c), 1.0 / 3.0);
        }
    }
    if net.zone_slot[16].is_some() {
        for &c in me
            .graveyard_followers
            .iter()
            .chain(me.destroyed_amulets.iter())
        {
            add(16, card_k(c), 1.0 / 3.0);
        }
    }
    if net.zone_slot[17].is_some() {
        for &c in opp.ext.played.iter() {
            add(17, card_k(c), 1.0 / 3.0);
        }
    }
    let base = net.n_zones * v;
    let b = |x: bool| if x { 1.0 } else { 0.0 };
    let (m, o) = (&sums[0], &sums[1]);
    let head: [f64; SCALARS.len() - N_STATE_SCALARS] = [
        me.leader_hp as f64 / 20.0,
        opp.leader_hp as f64 / 20.0,
        me.max_pp as f64 / 10.0,
        opp.max_pp as f64 / 10.0,
        me.turn_count as f64 / 10.0,
        opp.turn_count as f64 / 10.0,
        me.pp as f64 / 10.0,
        me.ep as f64 / 3.0,
        me.sep as f64 / 2.0,
        opp.ep as f64 / 3.0,
        opp.sep as f64 / 2.0,
        b(me.extra_pp_available),
        b(opp.extra_pp_available),
        me.hand.len() as f64 / 9.0,
        opp.hand.len() as f64 / 9.0,
        me.deck.len() as f64 / 40.0,
        opp.deck.len() as f64 / 40.0,
        me.graveyard.min(30) as f64 / 20.0,
        opp.graveyard.min(30) as f64 / 20.0,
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
        me.ext.entered.len() as f64 / 20.0,
        opp.ext.entered.len() as f64 / 20.0,
        me.ext.evolved_count as f64 / 5.0,
        opp.ext.evolved_count as f64 / 5.0,
        me.ext.faith.as_ref().map_or(0.0, |f| f.value as f64 / 10.0),
        opp.ext
            .faith
            .as_ref()
            .map_or(0.0, |f| f.value as f64 / 10.0),
        me.ext.played_costs.count_ones() as f64 / 10.0,
        opp.ext.played_costs.count_ones() as f64 / 10.0,
    ];
    // 足した入力を持たないモデルでは、評価のたびに山札・手札を回さない
    let tail = if net.scalar_slot[head.len()..].iter().any(Option::is_some) {
        state_scalars(me, opp)
    } else {
        [0.0; N_STATE_SCALARS]
    };
    for (j, &x) in head.iter().chain(&tail).enumerate() {
        if let Some(k) = net.scalar_slot[j] {
            if x != 0.0 {
                emit(base + k, x);
            }
        }
    }
}

thread_local! {
    static BUF: RefCell<(Vec<f32>, Vec<f32>)> = const { RefCell::new((Vec::new(), Vec::new())) };
    static EXACT_BUF: RefCell<(Acc, Vec<f64>, Vec<f64>)> = const { RefCell::new((Acc(Vec::new()), Vec::new(), Vec::new())) };
    static BOARD_BUF: RefCell<BoardBuf> = RefCell::new(BoardBuf::default());
}

const VNBIN_MAGIC: &[u8; 8] = b"SVWB_VN1";

#[derive(serde::Deserialize)]
struct VnBinMeta {
    kind: String,
    version: i32,
    vocab: Vec<String>,
    zones: Vec<String>,
    scalars: Vec<String>,
    hidden: usize,
    #[serde(default)]
    layer_sizes: Vec<usize>,
    b2: f64,
    a: f64,
    c: f64,
    #[serde(rename = "baseWeights", default)]
    base_weights: serde_json::Map<String, serde_json::Value>,
}

pub(crate) fn f16_to_f32(bits: u16) -> f32 {
    let sign = if (bits & 0x8000) != 0 {
        -1.0f32
    } else {
        1.0f32
    };
    let exp = ((bits >> 10) & 0x1f) as i32;
    let frac = (bits & 0x03ff) as u32;
    if exp == 0 {
        if frac == 0 {
            sign * 0.0
        } else {
            sign * (frac as f32) * 2.0f32.powi(-24)
        }
    } else if exp == 31 {
        if frac == 0 {
            sign * f32::INFINITY
        } else {
            f32::NAN
        }
    } else {
        sign * (1.0 + (frac as f32) / 1024.0) * 2.0f32.powi(exp - 15)
    }
}

fn read_vnbin_vec(cursor: &mut &[u8], count: usize, dtype: u8) -> Result<Vec<f32>, String> {
    let elem_size = if dtype == 1 { 4 } else { 2 };
    let need = count
        .checked_mul(elem_size)
        .ok_or_else(|| "VNBIN の要素数が大きすぎます".to_string())?;
    if cursor.len() < need {
        return Err("VNBIN の重みデータが途中で切れています".into());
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

/// 探索の extraEval（既定の補正。評価の点数の単位）。
/// どちらかのデッキがローテーションなら、ローテーションの補正を使う（既定の補正はローテーションのカードを入力に持たず、
/// 流用すると点数がカードの中身と関係なく動く）。ローテーションの補正が無ければ（渡していない WASM）補正なし
pub fn value_net_eval(s: &GameState, p: PlayerIndex, phase: ValuePhase) -> f64 {
    if s.players.iter().any(|pl| pl.ext.rotation) {
        return rotation_value_net().map_or(0.0, |net| net.eval(s, p, phase));
    }
    default_value_net().eval(s, p, phase)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f16_conversion_matches_ieee754() {
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert_eq!(f16_to_f32(0x3c00), 1.0);
        assert_eq!(f16_to_f32(0xbc00), -1.0);
        assert_eq!(f16_to_f32(0x4000), 2.0);
        assert_eq!(f16_to_f32(0x3800), 0.5);
        // 最小の非正規化数 = 2^-24
        assert!((f16_to_f32(0x0001) - 2.0f32.powi(-24)).abs() < 1e-12);
    }

    #[test]
    fn vnbin_roundtrip_f16_and_f32() {
        let meta = serde_json::json!({
            "kind": "td-value-net",
            "version": 1,
            "vocab": ["10001110"],
            "zones": ["myHand", "myDeck", "oppGrave", "myGrave"],
            "scalars": ["myHp"],
            "hidden": 2,
            "layer_sizes": [2],
            "b2": 0.1,
            "a": 0.08,
            "c": 0.2,
            "baseWeights": {}
        });
        let meta_bytes = serde_json::to_vec(&meta).unwrap();
        // n_in = 4*1 + 1 = 5, w1: 10, b1: 2, l0.w: 4, l0.b: 2, w2: 2 => 計 20 要素
        let weights: Vec<f32> = (0..20).map(|i| (i as f32 - 10.0) * 0.25).collect();
        let mut buf = Vec::new();
        buf.extend_from_slice(VNBIN_MAGIC);
        buf.extend_from_slice(&[1u8, 0, 0, 0]); // f32
        buf.extend_from_slice(&(meta_bytes.len() as u32).to_le_bytes());
        buf.extend_from_slice(&meta_bytes);
        for &w in &weights {
            buf.extend_from_slice(&w.to_le_bytes());
        }
        let net = ValueNet::from_vnbin(&buf).expect("vnbin f32 load");
        assert_eq!(net.hidden, 2);
        assert_eq!(net.n_zones, 4);
        assert_eq!(net.w1.len(), 10);
        assert_eq!(net.layers.len(), 1);
        assert!((net.w1[0] - (-2.5)).abs() < 1e-6);
        assert!((net.w2[1] - 2.25).abs() < 1e-6);
    }
}
