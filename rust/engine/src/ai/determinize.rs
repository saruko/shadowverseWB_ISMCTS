//! 情報集合の determinization（src/ai/determinize.ts）。視点のプレイヤーから見て矛盾しない「ありうる局面」を作る。

use super::Rng;
use crate::data::CardIdx;
use crate::state::*;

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

/// viewer から見えない情報（相手の手札・山札の中身と、相手がどのカードを捨てたか、山札の順番、乱数の状態）を並べ直した局面。
/// peek_opp_hand なら相手の手札は実際のまま（実験用）
pub fn determinize(
    state: &GameState,
    viewer: PlayerIndex,
    rng: &mut Rng,
    peek_opp_hand: bool,
) -> GameState {
    determinize_with_belief(state, viewer, rng, peek_opp_hand, false)
}

/// 相手の手札の古さ（iid 順）と相手の最大 PP に基づき、プレイされずに残っているカードほど
/// 高コストである確率が高いという重み付けで相手手札をサンプリングする determinization。
/// belief が false のときは従来の determinize と完全に同じ乱数消費・同じ結果を返す。
pub fn determinize_with_belief(
    state: &GameState,
    viewer: PlayerIndex,
    rng: &mut Rng,
    peek_opp_hand: bool,
    belief: bool,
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
