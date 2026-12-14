//! 打ち比べ（SearchOptions.rollout）: 探索の点数の高い順に選んだ並びを、ターン末から軽い探索どうしで最後まで何回も打ち、
//! 勝ち数で選び直す。docs/ai-notes.md「打ち比べを探索に組み込む」

use super::converging::settle_converging_trades_with;
use super::determinize::determinize_with_belief;
use super::keys::TurnOrderSet;
use super::lethal::reset_lethal;
use super::search::{resample_own_draws, SearchAgent, SearchOptions};
use super::{Agent, Rng};
use crate::game::{acting_player, apply_action, legal_actions};
use crate::state::*;
use std::rc::Rc;

/// 打ち比べの設定
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RolloutOptions {
    /// 打ち比べる並びの数（最初の手の違うもの。探索の 1 位を含む）
    pub top: usize,
    /// 1 つの並びを最後まで打つ回数
    pub games: usize,
    /// 自分のこのターンから使う
    pub from_turn: i32,
    /// 探索の 1 位より、この数以上多く勝った並びがあるときだけ替える（1 以上）
    pub margin: usize,
    /// 最後まで打つ軽い探索のビームの幅
    pub beam_width: usize,
}

impl Default for RolloutOptions {
    fn default() -> Self {
        RolloutOptions {
            top: 3,
            games: 32,
            from_turn: 5,
            margin: 1,
            beam_width: 8,
        }
    }
}

/// 最後まで打つ軽い探索: 評価は base と同じで、ビームは 1 回、相手のターンは読まず、リーサルの全探索もしない
pub fn light_options(base: &SearchOptions, beam_width: usize) -> SearchOptions {
    SearchOptions {
        samples: 1,
        beam_width,
        rescore_top: 0,
        opponent_search: None,
        mcts: None,
        lethal_exact_states: 0,
        record_reads: false,
        rollout: None,
        ..base.clone()
    }
}

/// state から両者とも opts の探索 AI で最後まで打ち、勝った側を返す
pub fn roll_to_end(mut state: GameState, opts: &SearchOptions, seed: u32) -> Option<PlayerIndex> {
    let mut agents = [
        SearchAgent::new(opts.clone()),
        SearchAgent::new(opts.clone()),
    ];
    let mut rng = Rng::new(seed);
    let mut n = 0;
    while state.phase != Phase::Ended {
        n += 1;
        assert!(n <= 10001, "打ち比べのアクション数が上限を超えました");
        let legal = legal_actions(&state);
        let actor = acting_player(&state);
        let action = agents[actor].choose_action(&state, &legal, &mut rng);
        state = apply_action(&state, &action);
    }
    state.winner
}

/// 並び（探索を始めた局面とターン末の局面。探索の点数の高い順）を打ち比べて選んだ添字。
/// 先頭（探索の 1 位）がターン末まで決まっていない・比べる相手が無いなら 0
pub fn pick(
    plans: &[(Rc<GameState>, Rc<GameState>)],
    p: PlayerIndex,
    opts: &SearchOptions,
    ro: &RolloutOptions,
    rng: &mut Rng,
) -> usize {
    let mut seen = TurnOrderSet::default();
    // (plans の添字, 合流する相打ちを打った後のターン末の局面)
    let mut cands: Vec<(usize, Rc<GameState>)> = Vec::new();
    for (i, (_, end)) in plans.iter().enumerate() {
        if cands.len() >= ro.top {
            break;
        }
        let settled = opts
            .settle_trades
            .then(|| settle_converging_trades_with(end, p, opts.dominance))
            .flatten()
            .map_or_else(|| end.clone(), Rc::new);
        let can_end = settled.phase != Phase::Ended
            && settled.active == p
            && legal_actions(&settled).contains(&Action::EndTurn);
        if can_end && seen.add(&settled) {
            cands.push((i, settled));
        } else if i == 0 {
            return 0;
        }
    }
    if cands.len() < 2 {
        return 0;
    }
    let light = light_options(opts, ro.beam_width);
    let mut wins = vec![0usize; cands.len()];
    for _ in 0..ro.games {
        // 同じ回はどの並びも同じ乱数
        let seed = rng.int(u32::MAX as usize) as u32;
        for (k, (i, end)) in cands.iter().enumerate() {
            let mut r = Rng::new(seed);
            let mut d = determinize_with_belief(
                end,
                p,
                &mut r,
                opts.peek_opp_hand,
                opts.belief_opp_hand,
                opts.keep_opp_public,
                opts.infer_opp_deck.as_deref(),
            );
            // このターンに引いたカードは探索が想像したものなので、良い引きの並びが得をしないよう引き直す
            resample_own_draws(&mut d, &plans[*i].0, p, &mut r);
            let start = apply_action(&d, &Action::EndTurn);
            wins[k] += usize::from(roll_to_end(start, &light, seed ^ 0x9e3779b9) == Some(p));
        }
    }
    // 打ち比べの中で見つけたリーサルの手順を、実際の試合に残さない
    reset_lethal();
    let mut best = 0;
    for k in 1..cands.len() {
        if wins[k] >= wins[0] + ro.margin.max(1) && wins[k] > wins[best] {
            best = k;
        }
    }
    cands[best].0
}
