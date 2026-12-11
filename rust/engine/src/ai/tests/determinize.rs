//! determinization（tests/ai.test.ts の「determinization」）

use super::*;
use crate::ai::determinize::determinize;
use crate::data::{CardFilter, CardType};

/// 両者がマリガンを済ませた局面
fn after_mulligan() -> GameState {
    let s = new_game(deck_at(0), deck_at(1), 3);
    let s = apply(&s, &legal_actions(&s)[0]);
    apply(&s, &legal_actions(&s)[0])
}

#[test]
fn keeps_own_cards_and_shuffles_hidden_ones() {
    let mut s = after_mulligan();
    let viewer = s.active;
    let opp = opponent(viewer);
    let fairy = id("フェアリー");
    // 効果で手札に加えたトークンは中身が公開されている
    let mut h = s.new_hand_card(fairy, None);
    h.revealed = true;
    s.players[opp].hand.make_mut().push(h);
    let hidden = |st: &GameState| {
        let pl = &st.players[opp];
        let mut v: Vec<CardIdx> = pl
            .hand
            .iter()
            .filter(|h| h.card != fairy)
            .map(|h| h.card)
            .chain(pl.deck.iter().map(|r| r.card))
            .collect();
        v.sort();
        v
    };
    let deck_cards = |st: &GameState| {
        let mut v: Vec<CardIdx> = st.players[viewer].deck.iter().map(|r| r.card).collect();
        v.sort();
        v
    };

    let d = determinize(&s, viewer, &mut Rng::new(1), false);
    assert_eq!(
        player_part(&d, viewer, "hand"),
        player_part(&s, viewer, "hand")
    );
    assert_eq!(
        player_part(&d, viewer, "board"),
        player_part(&s, viewer, "board")
    );
    assert_eq!(deck_cards(&d), deck_cards(&s));
    let iids = |st: &GameState| {
        st.players[opp]
            .hand
            .iter()
            .map(|h| h.iid)
            .collect::<Vec<_>>()
    };
    assert_eq!(iids(&d), iids(&s));
    assert_eq!(d.players[opp].hand.last().map(|h| h.card), Some(fairy));
    assert_eq!(hidden(&d), hidden(&s));
    assert_ne!(d.rng, s.rng);
    // 元の局面は変更しない（同じ乱数なら同じ局面）
    assert_eq!(
        canon(&determinize(&s, viewer, &mut Rng::new(1), false)),
        canon(&d)
    );
}

#[test]
fn keeps_revealed_cards_and_respects_draw_conditions() {
    let mut s = after_mulligan();
    let viewer = s.active;
    let opp = opponent(viewer);
    let spell: &'static CardFilter = Box::leak(Box::new(CardFilter {
        ctype: Some(CardType::Spell),
        ..CardFilter::default()
    }));
    let any: &'static CardFilter = Box::leak(Box::new(CardFilter::default()));
    {
        let hand = &mut s.players[opp].hand;
        hand.make_mut()[0].revealed = true;
        hand.make_mut()[1].drawn_by = Some(DrawHint {
            filter: spell,
            cost_eq: None,
        });
        hand.make_mut()[2].drawn_by = Some(DrawHint {
            filter: any,
            cost_eq: Some(1),
        });
    }
    let pl = &s.players[opp];
    let rest: Vec<CardIdx> = pl.hand[1..]
        .iter()
        .map(|h| h.card)
        .chain(pl.deck.iter().map(|r| r.card))
        .collect();
    let has_spell = rest.iter().any(|&c| card(c).ctype == CardType::Spell);
    let has_cost1 = rest.iter().any(|&c| card(c).cost == 1);
    let opp_hand: Vec<CardIdx> = pl.hand.iter().map(|h| h.card).collect();
    let mut rng = Rng::new(5);
    for _ in 0..20 {
        let d = determinize(&s, viewer, &mut rng, false);
        let h = &d.players[opp].hand;
        assert_eq!(h[0].card, opp_hand[0]);
        if has_spell {
            assert_eq!(card(h[1].card).ctype, CardType::Spell);
        }
        if has_cost1 {
            assert_eq!(card(h[2].card).cost, 1);
        }
        // 実験用の設定では相手の手札を実際のまま残す
        let peek = determinize(&s, viewer, &mut rng, true);
        let cards: Vec<CardIdx> = peek.players[opp].hand.iter().map(|h| h.card).collect();
        assert_eq!(cards, opp_hand);
    }
}

/// 山札に戻ったカードの手札での状態を、山札の iid の i 枚目に付ける
fn keep_state(s: &mut GameState, p: PlayerIndex, i: usize, boosts: i32) -> Iid {
    let r = s.players[p].deck[i];
    let mut h = s.new_hand_card(r.card, Some(r.iid));
    h.boosts = boosts;
    s.players[p].deck_kept.push(h);
    r.iid
}

#[test]
fn keeps_own_deck_states_and_drops_hidden_ones() {
    // 自分の山札に戻ったカードの状態はそのカードに付けたまま並べ直す。相手の山札のものは伏せた手札と同じく作り直す
    let mut s = after_mulligan();
    let viewer = s.active;
    let opp = opponent(viewer);
    let mine = keep_state(&mut s, viewer, 3, 2);
    let card = s.players[viewer].deck[3].card;
    keep_state(&mut s, opp, 0, 4);
    let mut rng = Rng::new(7);
    for _ in 0..10 {
        let d = determinize(&s, viewer, &mut rng, false);
        let kept = &d.players[viewer].deck_kept;
        assert_eq!(kept.len(), 1);
        assert_eq!((kept[0].iid, kept[0].card, kept[0].boosts), (mine, card, 2));
        assert!(d.players[viewer]
            .deck
            .iter()
            .any(|r| r.iid == mine && r.card == card));
        assert!(d.players[opp].deck_kept.is_empty());
    }
}

#[test]
fn shuffles_hidden_discards_with_hidden_cards() {
    // 相手がどのカードを捨てたかは分からないので、伏せた手札・山札と合わせて並べ直し、残りを捨てたカードとする
    let mut s = after_mulligan();
    let viewer = s.active;
    let opp = opponent(viewer);
    let fairy = id("フェアリー");
    s.players[opp].hidden_discards = vec![fairy, fairy].into();
    let all = |st: &GameState| {
        let pl = &st.players[opp];
        let mut v: Vec<CardIdx> = pl
            .hand
            .iter()
            .map(|h| h.card)
            .chain(pl.deck.iter().map(|r| r.card))
            .chain(pl.hidden_discards.iter().copied())
            .collect();
        v.sort();
        v
    };
    let mut rng = Rng::new(11);
    let mut fairy_moved = false;
    for _ in 0..20 {
        let d = determinize(&s, viewer, &mut rng, false);
        assert_eq!(all(&d), all(&s));
        assert_eq!(d.players[opp].hidden_discards.len(), 2);
        assert_eq!(d.players[opp].hand.len(), s.players[opp].hand.len());
        assert_eq!(d.players[opp].deck.len(), s.players[opp].deck.len());
        fairy_moved |= d.players[opp].hidden_discards.iter().any(|&c| c != fairy);
        // 自分が捨てたカードは自分には分かっている
        assert_eq!(
            d.players[viewer].hidden_discards,
            s.players[viewer].hidden_discards
        );
    }
    assert!(fairy_moved);
}

#[test]
fn hidden_token_in_hand_is_shuffled() {
    // 公開の印のないトークン（山札から引いた、捨てる・戻すカードの候補だった）は伏せたカードと同じく並べ直す
    let mut s = after_mulligan();
    let viewer = s.active;
    let opp = opponent(viewer);
    let fairy = id("フェアリー");
    let h = s.new_hand_card(fairy, None);
    s.players[opp].hand.make_mut().push(h);
    let mut rng = Rng::new(3);
    let moved = (0..20).any(|_| {
        let d = determinize(&s, viewer, &mut rng, false);
        d.players[opp].hand.last().map(|h| h.card) != Some(fairy)
    });
    assert!(moved);
}

#[test]
fn replays_public_mods_on_redrawn_cards() {
    // 相手の手札・山札全体に公開された変更（PublicMod）は、引き直したカードが条件に合えば当て直す（2026-12-11）。
    // keep_public が false（凍結した物差しの引き直し）なら当て直さない。カードの割り当て（乱数）は同じ
    use crate::ai::determinize::determinize_with_belief;
    use crate::state_json::{state_from_json, state_to_json};
    let mut s = after_mulligan();
    let viewer = s.active;
    let opp = opponent(viewer);
    let follower: &'static CardFilter = Box::leak(Box::new(CardFilter {
        ctype: Some(CardType::Follower),
        ..Default::default()
    }));
    let cond = Some(DrawHint {
        filter: follower,
        cost_eq: None,
    });
    let hand: Vec<Iid> = s.players[opp].hand.iter().map(|h| h.iid).collect();
    let deck: Vec<Iid> = s.players[opp].deck.iter().map(|r| r.iid).collect();
    assert!(s.players[opp].hand.iter().all(|h| !h.revealed));
    let buff = |attack, defense| PublicOp::Buff { attack, defense };
    s.log_public(opp, hand.clone(), cond, false, buff(2, 1));
    s.log_public(opp, hand, None, false, PublicOp::Boost(3));
    s.log_public(opp, deck, cond, false, buff(1, 1));
    let on = determinize_with_belief(&s, viewer, &mut Rng::new(1), false, false, true, None);
    let off = determinize_with_belief(&s, viewer, &mut Rng::new(1), false, false, false, None);
    let is_follower = |c: CardIdx| card(c).ctype == CardType::Follower;
    for (a, b) in on.players[opp]
        .hand
        .iter()
        .zip(off.players[opp].hand.iter())
    {
        assert_eq!((a.iid, a.card), (b.iid, b.card));
        assert_eq!((a.boosts, b.boosts), (3, 0));
        let expected = if is_follower(a.card) { (2, 1) } else { (0, 0) };
        assert_eq!((a.attack_mod, a.defense_mod), expected);
    }
    assert!(off.players[opp].deck_kept.is_empty());
    for r in on.players[opp].deck.iter() {
        let kept = on.players[opp].deck_kept.iter().find(|h| h.iid == r.iid);
        assert_eq!(
            kept.map(|h| (h.attack_mod, h.defense_mod)),
            is_follower(r.card).then_some((1, 1))
        );
    }
    // 記録は局面の JSON でも受け渡す（ブラウザの AI の Worker 用）
    let back = state_from_json(&state_to_json(&s)).expect("局面");
    assert_eq!(
        state_to_json(&back).stringify(),
        state_to_json(&s).stringify()
    );
    assert_eq!(back.players[opp].public_mods.len(), 3);
}

#[test]
fn infers_hidden_cards_from_candidate_decks() {
    // inferOppDeck（2026-12-11）: 相手の伏せたカードは、実際のデッキではなく相手のクラスの候補のデッキから作る。
    // 候補にクラスの合うデッキが無ければ、実際のカードのまま（infer なしと同じ結果）
    use crate::ai::determinize::{determinize_with_belief, OppDeckPrior, PriorDeck};
    let s = after_mulligan();
    let viewer = s.active;
    let opp = opponent(viewer);
    // 相手と同じクラスのカード 1 種だけの候補（実際のデッキとは違う）
    let x = *deck_at(opp)
        .iter()
        .find(|&&c| card(c).class != ClassId::Neutral)
        .expect("クラスのカード");
    let cand = PriorDeck::new("cand", &[x; 40], 1.0);
    let other = PriorDeck::new("other", deck_at(viewer), 1.0);
    assert_ne!(cand.class, other.class);
    let hidden = |st: &GameState| -> Vec<CardIdx> {
        let pl = &st.players[opp];
        pl.hand
            .iter()
            .filter(|h| !h.revealed)
            .map(|h| h.card)
            .chain(pl.deck.iter().map(|r| r.card))
            .collect()
    };
    let prior = OppDeckPrior {
        decks: vec![cand, other.clone()],
        eps: 0.05,
    };
    for seed in 0..5 {
        let d = determinize_with_belief(
            &s,
            viewer,
            &mut Rng::new(seed),
            false,
            false,
            true,
            Some(&prior),
        );
        let h = hidden(&d);
        assert_eq!(h.len(), hidden(&s).len());
        assert!(h.iter().all(|&c| c == x));
        assert_eq!(
            player_part(&d, viewer, "hand"),
            player_part(&s, viewer, "hand")
        );
    }
    let none = OppDeckPrior {
        decks: vec![other],
        eps: 0.05,
    };
    let a = determinize_with_belief(
        &s,
        viewer,
        &mut Rng::new(1),
        false,
        false,
        true,
        Some(&none),
    );
    let b = determinize_with_belief(&s, viewer, &mut Rng::new(1), false, false, true, None);
    assert_eq!(canon(&a), canon(&b));
}

#[test]
fn public_deck_counts_merge_played_and_entered() {
    // プレイしたカードと場に出たフォロワーは多い方を取り（二重に数えない）、公開された手札は足す。トークンは数えない
    use crate::ai::determinize::public_deck_counts;
    let mut s = after_mulligan();
    let p = s.active;
    let cards: Vec<CardIdx> = {
        let mut v: Vec<CardIdx> = deck_at(p)
            .iter()
            .copied()
            .filter(|&c| !card(c).token)
            .collect();
        v.sort();
        v.dedup();
        v
    };
    let (a, b, c) = (cards[0], cards[1], cards[2]);
    let fairy = id("フェアリー");
    let mut h = s.new_hand_card(c, None);
    h.revealed = true;
    let pl = &mut s.players[p];
    pl.ext.played = vec![a, a, b].into();
    pl.ext.entered = {
        let mut v = vec![a, fairy];
        v.sort();
        v.into()
    };
    pl.hand.make_mut().push(h);
    let got = public_deck_counts(&s.players[p]);
    let n = |k: CardIdx| got.iter().find(|x| x.0 == k).map_or(0, |x| x.1);
    assert_eq!((n(a), n(b), n(fairy)), (2, 1, 0));
    assert!(n(c) >= 1);
}
