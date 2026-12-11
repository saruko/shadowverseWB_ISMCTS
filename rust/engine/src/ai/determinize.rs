//! 情報集合の determinization（src/ai/determinize.ts）。視点のプレイヤーから見て矛盾しない「ありうる局面」を作る。

use super::rhino::deck_class_of;
use super::Rng;
use crate::data::{data, CardIdx, ClassId, On};
use crate::state::*;
use std::collections::BTreeMap;

/// 相手のデッキの候補（環境のデッキ）と事前の重み（inferOppDeck、2026-12-11）。
/// これを渡すと、相手の伏せたカード（手札・山札・捨てたカード）を、相手の実際のデッキではなく、
/// 公開された情報（クラスと、相手がプレイした・場に出したカード）から推定した候補のデッキで引き直す。
/// 実機では相手のデッキリストは分からないので、その条件で AI を測るためのもの
#[derive(Clone, Debug)]
pub struct OppDeckPrior {
    pub decks: Vec<PriorDeck>,
    /// 候補のデッキに無い（または枚数を超える）カードが見えたとき、そのカード 1 種ごとに尤度に掛ける値
    pub eps: f64,
}

#[derive(Clone, Debug)]
pub struct PriorDeck {
    pub name: String,
    pub class: ClassId,
    pub weight: f64,
    /// カードごとの枚数（カードの順）
    pub counts: Vec<(CardIdx, u32)>,
}

impl PriorDeck {
    pub fn new(name: &str, cards: &[CardIdx], weight: f64) -> PriorDeck {
        let mut m: BTreeMap<CardIdx, u32> = BTreeMap::new();
        for &c in cards {
            *m.entry(c).or_default() += 1;
        }
        PriorDeck {
            name: name.to_string(),
            class: cards
                .iter()
                .map(|&c| card(c).class)
                .find(|c| *c != ClassId::Neutral)
                .unwrap_or(ClassId::Neutral),
            weight,
            counts: m.into_iter().collect(),
        }
    }

    fn count(&self, c: CardIdx) -> u32 {
        self.counts
            .binary_search_by_key(&c, |x| x.0)
            .map_or(0, |i| self.counts[i].1)
    }
}

/// プレイヤー pl が公開したカードのうち、デッキから来たとみなす枚数（トークンを除く、カードの順）。
/// 手札からプレイしたカード・場に出たフォロワー・場と破壊されたアミュレットの、カードごとに多い方に、
/// 中身の公開されている手札のカードを足す（プレイして場に出たカードを二重に数えないため多い方を取る）
pub fn public_deck_counts(pl: &PlayerState) -> Vec<(CardIdx, u32)> {
    let mut played: BTreeMap<CardIdx, u32> = BTreeMap::new();
    let mut entered: BTreeMap<CardIdx, u32> = BTreeMap::new();
    let mut amulets: BTreeMap<CardIdx, u32> = BTreeMap::new();
    let mut revealed: BTreeMap<CardIdx, u32> = BTreeMap::new();
    for &c in pl.ext.played.iter() {
        *played.entry(c).or_default() += 1;
    }
    for &c in pl.ext.entered.iter() {
        *entered.entry(c).or_default() += 1;
    }
    for c in pl.board.iter().filter(|c| !c.is_follower) {
        *amulets.entry(c.card).or_default() += 1;
    }
    for &c in pl.destroyed_amulets.iter() {
        *amulets.entry(c).or_default() += 1;
    }
    for h in pl.hand.iter().filter(|h| is_public(h)) {
        *revealed.entry(h.card).or_default() += 1;
    }
    let mut out: BTreeMap<CardIdx, u32> = BTreeMap::new();
    for m in [&played, &entered, &amulets] {
        for (&c, &n) in m {
            let e = out.entry(c).or_default();
            *e = (*e).max(n);
        }
    }
    for (&c, &n) in &revealed {
        *out.entry(c).or_default() += n;
    }
    out.into_iter().filter(|&(c, _)| !card(c).token).collect()
}

/// 相手 o の伏せたカード n 枚を、推定したデッキから作る。相手のクラスの候補が無ければ None（実際のカードのまま）。
/// 候補の重みは「事前の重み × 公開されたカードのうち候補に無い（枚数を超える）種類ごとに eps」。
/// 選んだ候補から公開された枚数を引き、多ければ乱数で n 枚に減らし、足りなければ候補のカードから足す
fn inferred_pool(
    prior: &OppDeckPrior,
    s: &GameState,
    o: PlayerIndex,
    n: usize,
    rng: &mut Rng,
) -> Option<Vec<CardIdx>> {
    let class = deck_class_of(s, o);
    let seen = public_deck_counts(&s.players[o]);
    let weights: Vec<(usize, f64)> = prior
        .decks
        .iter()
        .enumerate()
        .filter(|(_, d)| d.class == class)
        .map(|(i, d)| {
            let miss = seen.iter().filter(|&&(c, k)| d.count(c) < k).count();
            (i, d.weight * prior.eps.powi(miss as i32))
        })
        .collect();
    let total: f64 = weights.iter().map(|x| x.1).sum();
    if weights.is_empty() || total <= 0.0 {
        return None;
    }
    let (u, next) = next_random(rng.state);
    rng.state = next;
    let mut r = u * total;
    let mut pick = weights[weights.len() - 1].0;
    for &(i, w) in &weights {
        r -= w;
        if r <= 0.0 {
            pick = i;
            break;
        }
    }
    let d = &prior.decks[pick];
    let mut pool: Vec<CardIdx> = Vec::new();
    let mut all: Vec<CardIdx> = Vec::new();
    for &(c, k) in &d.counts {
        let used = seen
            .binary_search_by_key(&c, |x| x.0)
            .map_or(0, |i| seen[i].1);
        pool.extend(std::iter::repeat_n(c, k.saturating_sub(used) as usize));
        all.extend(std::iter::repeat_n(c, k as usize));
    }
    rng.shuffle(&mut pool);
    pool.truncate(n);
    while pool.len() < n && !all.is_empty() {
        pool.push(all[rng.int(all.len())]);
    }
    (pool.len() == n).then_some(pool)
}

/// 相手にも中身が分かっている手札のカード。効果で加えたトークンは revealed を持つ。
/// 山札から引いたトークンや、捨てる・山札に戻すカードを選んだときの候補だったトークンは分からない
fn is_public(h: &HandCard) -> bool {
    h.revealed
}

fn matches_hint(c: CardIdx, hint: &DrawHint) -> bool {
    let cd = card(c);
    let f = hint.filter;
    if let Some(t) = f.ctype {
        if cd.ctype != t {
            return false;
        }
    }
    if let Some(t) = f.tribe {
        if !cd.tribes.contains(&t) {
            return false;
        }
    }
    if let Some(cl) = f.class {
        if cd.class != cl {
            return false;
        }
    }
    if let Some(ids) = &f.ids {
        if !ids.contains(&c) {
            return false;
        }
    }
    if let Some(m) = f.cost_max {
        if cd.cost > m {
            return false;
        }
    }
    if let Some(e) = hint.cost_eq {
        if cd.cost != e {
            return false;
        }
    }
    true
}

/// 公開された変更の記録（PublicMod）の条件に、手札のカード h（引き直したカードと、それまでに当て直した状態）が合うか。
/// 効果の処理の card_matches と同じ項目を見る。手札・山札のカードに無い条件（場のキーワード等）は合わない。
/// 判定できない条件（スロット・誘発したカードを除く、値で決まる元のコスト、ラストワードを持つ）は合うとみなす
fn public_cond_matches(h: &HandCard, hint: &DrawHint) -> bool {
    let f = hint.filter;
    let cid = h.card;
    let cd = card(cid);
    let cost = hand_cost(h);
    let oc = cd.cost;
    !(f.ctype.is_some_and(|t| cd.ctype != t)
        || f.tribe.is_some_and(|t| !cd.tribes.contains(&t))
        || f.not_tribe.is_some_and(|t| cd.tribes.contains(&t))
        || f.class.is_some_and(|c| cd.class != c)
        || f.ids.as_ref().is_some_and(|ids| !ids.contains(&cid))
        || f.cost_max.is_some_and(|m| cost > m)
        || f.cost_min.is_some_and(|m| cost < m)
        || f.cost_in.as_ref().is_some_and(|v| !v.contains(&cost))
        || hint.cost_eq.is_some_and(|e| cost != e)
        || f.original_cost_min.is_some_and(|m| oc < m)
        || f.original_cost_max.is_some_and(|m| oc > m)
        || f.original_cost_eq.is_some_and(|m| oc != m)
        || f.original_cost_in
            .as_ref()
            .is_some_and(|v| !v.contains(&oc))
        || (f.spellboost
            && !abilities_of(cid)
                .abilities
                .iter()
                .any(|a| a.trigger.on() == On::Spellboost))
        || (f.earth_sigil && !cd.earth_sigil)
        || (f.evidence && !cd.evidence)
        || f.card_keyword
            .is_some_and(|k| !cd.keywords.has(k) && !h.keywords.has(k))
        || f.keyword.is_some()
        || f.defense_max.is_some()
        || f.not_evolved)
}

/// 持ち主 o の公開された変更の記録を、引き直したカードの状態 h に記録の順に当て直す。
/// そのとき h のカード（iid）がゾーンにあり、条件に合う記録だけ。ターン終了までの変更は、そのターンの記録だけ
fn replay_public(s: &GameState, o: PlayerIndex, h: &mut HandCard) {
    let uses_gauge = &data().uses_gauge;
    for m in s.players[o].public_mods.iter() {
        if m.iids.binary_search(&h.iid).is_err()
            || (m.op.is_temp() && m.turn != s.turn)
            || (m.uses_gauge && !uses_gauge[h.card as usize])
            || m.cond.as_ref().is_some_and(|c| !public_cond_matches(h, c))
        {
            continue;
        }
        m.op.apply(h);
    }
}

/// viewer から見えない情報（相手の手札・山札の中身と、相手がどのカードを捨てたか、山札の順番、乱数の状態）を並べ直した局面。
/// peek_opp_hand なら相手の手札は実際のまま（実験用）。
/// 相手の伏せたカードに公開された変更（スペルブーストの回数・全体へのバフ等）は当て直さない（2026-12-11 より前と同じ。
/// 凍結した物差しが使う致死の確認・マリガン等のため）。当て直すのは determinize_with_belief の keep_public
pub fn determinize(
    state: &GameState,
    viewer: PlayerIndex,
    rng: &mut Rng,
    peek_opp_hand: bool,
) -> GameState {
    determinize_with_belief(state, viewer, rng, peek_opp_hand, false, false, None)
}

/// 相手の手札の古さ（iid 順）と相手の最大 PP に基づき、プレイされずに残っているカードほど
/// 高コストである確率が高いという重み付けで相手手札をサンプリングする determinization。
/// belief が false のときは従来の determinize と完全に同じ乱数消費・同じ結果を返す。
/// keep_public なら、相手の伏せた手札・山札に公開された変更の記録（PublicMod）を、引き直したカードに当て直す
/// （乱数は使わないので、カードの割り当ては keep_public によらず同じ）。
/// infer があれば、伏せたカードの中身を相手の実際のデッキではなく推定したデッキから作る（OppDeckPrior。
/// None なら今までと同じ乱数の使い方・同じ結果）
pub fn determinize_with_belief(
    state: &GameState,
    viewer: PlayerIndex,
    rng: &mut Rng,
    peek_opp_hand: bool,
    belief: bool,
    keep_public: bool,
    infer: Option<&OppDeckPrior>,
) -> GameState {
    let mut s = state.clone();
    let o = opponent(viewer);
    rng.shuffle(s.players[viewer].deck.make_mut());

    let hidden: Vec<usize> = if peek_opp_hand {
        Vec::new()
    } else {
        (0..s.players[o].hand.len())
            .filter(|&i| !is_public(&s.players[o].hand[i]))
            .collect()
    };
    let opp = &s.players[o];
    let mut pool: Vec<CardIdx> = hidden
        .iter()
        .map(|&i| opp.hand[i].card)
        .chain(opp.deck.iter().map(|r| r.card))
        .chain(opp.hidden_discards.iter().copied())
        .collect();
    if let Some(prior) = infer {
        if let Some(p) = inferred_pool(prior, &s, o, pool.len(), rng) {
            pool = p;
        }
    }
    rng.shuffle(&mut pool);
    // 条件付きで引いたカードから先に、条件に合うカードを取る
    let mut assigned: Vec<(Iid, CardIdx)> = Vec::new();
    for &i in &hidden {
        let h = &opp.hand[i];
        let Some(hint) = &h.drawn_by else { continue };
        if let Some(idx) = pool.iter().position(|&c| matches_hint(c, hint)) {
            assigned.push((h.iid, pool.remove(idx)));
        }
    }
    if belief && !hidden.is_empty() && opp.turn_count >= 2 {
        // 未割り当ての非公開手札を iid 昇順（古い手札ほど先）に並べ、重み付き無復元抽出する
        let mut unassigned: Vec<usize> = hidden
            .iter()
            .copied()
            .filter(|&i| {
                let iid = opp.hand[i].iid;
                !assigned.iter().any(|(x, _)| *x == iid)
            })
            .collect();
        unassigned.sort_by_key(|&i| opp.hand[i].iid);
        let n_un = unassigned.len();
        let opp_max_pp = opp.max_pp.max(1);
        for (rank, &i) in unassigned.iter().enumerate() {
            if pool.is_empty() {
                break;
            }
            // 古い手札ほど age が 1.0 に近く、直近ドローほど 0.0 に近い
            let age = if n_un <= 1 {
                0.5
            } else {
                1.0 - (rank as f64) / ((n_un - 1) as f64)
            };
            let picked_idx = weighted_pick(&pool, opp_max_pp, age, rng);
            let c = pool.remove(picked_idx);
            assigned.push((opp.hand[i].iid, c));
        }
        // pool の残りは山札・hidden_discards に順番通り入れる（既にシャッフル済み）
        let mut k = 0;
        for i in 0..s.players[o].hand.len() {
            let iid = s.players[o].hand[i].iid;
            if let Some(&(_, c)) = assigned.iter().find(|(x, _)| *x == iid) {
                let h = s.new_hand_card(c, Some(iid));
                s.players[o].hand.make_mut()[i] = h;
            }
        }
        for r in s.players[o].deck.make_mut().iter_mut() {
            r.card = pool[k];
            k += 1;
        }
        if !s.players[o].hidden_discards.is_empty() {
            s.players[o].hidden_discards = pool[k..].to_vec().into();
        }
    } else {
        let mut k = 0;
        for &i in &hidden {
            let iid = opp.hand[i].iid;
            if !assigned.iter().any(|(x, _)| *x == iid) {
                assigned.push((iid, pool[k]));
                k += 1;
            }
        }
        for i in 0..s.players[o].hand.len() {
            let iid = s.players[o].hand[i].iid;
            if let Some(&(_, c)) = assigned.iter().find(|(x, _)| *x == iid) {
                let h = s.new_hand_card(c, Some(iid));
                s.players[o].hand.make_mut()[i] = h;
            }
        }
        for r in s.players[o].deck.make_mut().iter_mut() {
            r.card = pool[k];
            k += 1;
        }
        // 残りは、相手にはどれか分からない捨てたカード
        if !s.players[o].hidden_discards.is_empty() {
            s.players[o].hidden_discards = pool[k..].to_vec().into();
        }
    }
    // 山札に戻った相手のカードの状態も、伏せた手札と同じく作り直したものとみなす
    s.players[o].deck_kept.clear();
    if keep_public && !s.players[o].public_mods.is_empty() {
        // 引き直した伏せた手札と山札のカードに、公開された変更を当て直す（山札のカードの状態は deck_kept に）
        for &i in &hidden {
            // 割り当てられなかった（実際のカードのまま）伏せた手札は、実際の状態を持つので当て直さない
            if !assigned.iter().any(|(x, _)| *x == s.players[o].hand[i].iid) {
                continue;
            }
            let mut h = s.players[o].hand[i].clone();
            replay_public(&s, o, &mut h);
            s.players[o].hand.make_mut()[i] = h;
        }
        let deck: Vec<CardRef> = s.players[o].deck.to_vec();
        for r in deck {
            let mut h = s.new_hand_card(r.card, Some(r.iid));
            replay_public(&s, o, &mut h);
            if hand_state_changed(&h) {
                s.players[o].deck_kept.push(h);
            }
        }
    }
    let a = rng.int(1 << 30) as f64;
    let b = rng.int(4) as f64;
    s.rng = (a * 4.0 + b).floor() as u32;
    s
}

/// 相手の手札の古さ (age in [0, 1]) と直近最大 PP に応じて、pool から 1 枚重み付き選択する。
/// プレイできなかった高コストカードは手札に残りやすく、序盤にプレイ可能だった低コストカードは吐かれやすい。
fn weighted_pick(pool: &[CardIdx], opp_max_pp: i32, age: f64, rng: &mut Rng) -> usize {
    let mut total = 0.0;
    for &c in pool {
        total += card_hold_weight(card(c).cost, opp_max_pp, age);
    }
    if total <= 0.0 {
        return rng.int(pool.len());
    }
    let (u, next) = next_random(rng.state);
    rng.state = next;
    let mut r = u * total;
    for (idx, &c) in pool.iter().enumerate() {
        r -= card_hold_weight(card(c).cost, opp_max_pp, age);
        if r <= 0.0 {
            return idx;
        }
    }
    pool.len() - 1
}

#[inline]
fn card_hold_weight(cost: i32, opp_max_pp: i32, age: f64) -> f64 {
    if cost > opp_max_pp {
        // まだプレイできなかった高コストは古い手札ほど残りやすい
        1.0 + 1.5 * age
    } else if cost <= 2 {
        // 低コストは早いターンに消費されやすい
        1.0 / (1.0 + 1.2 * age)
    } else {
        1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn belief_weights_favor_unplayable_high_cost_for_old_cards() {
        let w_high_old = card_hold_weight(7, 4, 1.0);
        let w_low_old = card_hold_weight(2, 4, 1.0);
        let w_high_new = card_hold_weight(7, 4, 0.0);
        let w_low_new = card_hold_weight(2, 4, 0.0);
        assert!(w_high_old > w_low_old * 4.0);
        assert!((w_high_new - 1.0).abs() < 1e-9);
        assert!((w_low_new - 1.0).abs() < 1e-9);
    }
}
