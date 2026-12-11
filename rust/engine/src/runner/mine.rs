//! 悪手の候補を拾う（2026-12-11）。
//!
//!   svwb mine --games N [--start S] [--decks <デッキ>,…] [--shallow '<設定>'] [--deep '<設定>'] --out 結果.jsonl
//!
//! compare と同じ組み方で shallow の設定どうしの試合を打ち（同じ AI どうしなので、席を入れ替えた鏡の 2 試合は同じ試合になる。試合番号ごとに 1 試合）、
//! 各プレイヤーのターンの最初の手番の局面で、shallow と deep の「AI の考え」（think）を同じシードで出す。
//! deep は予算を増やした読み（既定は引き直し 24 回・ビームの幅 256・読み直す手 8・相手のターンを読む幅 32）。
//! think は MCTS（"mcts"）を使わないので、deep にも MCTS は効かない。
//!
//! 1 局面 1 行の JSON Lines を書く。
//! - `gap`: deep の候補の中で、deep が選んだ最初の手の値から shallow が選んだ最初の手の値を引いたもの（大きいほど shallow の手が悪い）。
//!   値は読み直した候補の value。shallow の手を deep が読み直していなければ null で、`shallowUnread` が true
//! - `deepLethal`・`shallowLethal`: それぞれがリーサルを見つけたか（deep だけが見つけたら、shallow はリーサルを逃している）
//! - 最初の手が違う局面だけ、局面（`state`）と両者の並び（`shallowSteps`・`deepSteps`）を書く。
//!   同じ局面は、ターンごとの deep の値（`deepValue`。評価の落ち込みを見る用）だけを書く

use super::compare::compare_setup;
use super::deck_compare::read_deck;
use super::options::compare_options;
use super::parallel::parallel_map;
use super::{compare_decks, seconds_since};
use crate::ai::search::{MulliganMode, SearchAgent, SearchOptions};
use crate::ai::think::Thought;
use crate::ai::{Agent, Rng};
use crate::data::{data, Deck};
use crate::game::{acting_player, legal_actions};
use crate::json::Json;
use crate::sim::play_match;
use crate::state::{Action, GameState, Phase};
use crate::state_json::{action_to_json, state_to_json};
use std::io::Write;
use std::time::Instant;

const DEFAULT_DEEP: &str = r#"{"oppHandSamples":24,"beamWidth":256,"rescoreTop":8,"opponentSearch":{"beamWidth":32,"maxDepth":8,"extraEval":false}}"#;

/// 考えの中の手 a の値（読み直した候補の value。読み直していなければ None）
fn value_of(t: &Thought, a: &Action) -> Option<f64> {
    t.candidates
        .iter()
        .find(|c| &c.action == a)
        .and_then(|c| c.value)
}

fn steps_of(t: &Thought) -> Json {
    let steps = t
        .candidates
        .iter()
        .find(|c| c.action == t.chosen)
        .map(|c| c.steps.clone())
        .unwrap_or_else(|| vec![t.chosen.clone()]);
    Json::Arr(steps.iter().map(action_to_json).collect())
}

fn num_or_null(x: Option<f64>) -> Json {
    x.map(Json::Num).unwrap_or(Json::Null)
}

/// 局面 st（プレイヤーのターンの最初の手番）を shallow と deep で考えた 1 行
fn judge(st: &GameState, shallow: &SearchAgent, deep: &SearchAgent, seed: u32) -> Option<Json> {
    let legal = legal_actions(st);
    if legal.len() < 2 {
        return None;
    }
    let ts = shallow.think_with(st, &legal, &mut Rng::new(seed), None)?;
    let td = deep.think_with(st, &legal, &mut Rng::new(seed), None)?;
    let same = ts.chosen == td.chosen;
    let deep_value = value_of(&td, &td.chosen);
    let shallow_value = value_of(&td, &ts.chosen);
    let gap = match (deep_value, shallow_value) {
        (Some(d), Some(s)) => Some(d - s),
        _ => None,
    };
    let mut o: Vec<(String, Json)> = vec![
        ("player".into(), Json::Num(acting_player(st) as f64)),
        ("turn".into(), Json::Num(st.turn as f64)),
        ("sameFirst".into(), Json::Bool(same)),
        ("deepValue".into(), num_or_null(deep_value)),
        (
            "gap".into(),
            num_or_null(if same { Some(0.0) } else { gap }),
        ),
        (
            "shallowUnread".into(),
            Json::Bool(!same && shallow_value.is_none()),
        ),
        ("deepLethal".into(), Json::Bool(td.lethal.is_some())),
        ("shallowLethal".into(), Json::Bool(ts.lethal.is_some())),
    ];
    if !same {
        o.push(("shallowSteps".into(), steps_of(&ts)));
        o.push(("deepSteps".into(), steps_of(&td)));
        o.push(("state".into(), state_to_json(st)));
    }
    Some(Json::Obj(o))
}

/// 試合番号 g（swap）を shallow どうしで打ち、各ターンの最初の手番の局面を判定した行
fn mine_game(
    shallow: &SearchOptions,
    deep: &SearchOptions,
    decks: &[&'static Deck],
    g: u32,
    swap: bool,
) -> Vec<Json> {
    let (_, seats, seed) = compare_setup(decks, g, swap, true);
    // デフォルトデッキと違うデッキのマリガンは、返し方ごとに引き直しを試して選ぶ（compare と同じ）
    let opts = |o: &SearchOptions, d: &Deck| {
        let mut o = o.clone();
        if !data().decks.iter().any(|x| x.cards == d.cards) {
            o.mulligan = MulliganMode::Sample;
        }
        o
    };
    let mut a0 = SearchAgent::new(opts(shallow, seats[0]));
    let mut a1 = SearchAgent::new(opts(shallow, seats[1]));
    let mut starts: Vec<GameState> = Vec::new();
    let mut last: Option<(i32, usize)> = None;
    let mut agents: [&mut dyn Agent; 2] = [&mut a0, &mut a1];
    play_match(
        &mut agents,
        [&seats[0].cards, &seats[1].cards],
        seed,
        |s, _| {
            let key = (s.turn, s.active);
            if s.phase == Phase::Main
                && s.pending.is_none()
                && acting_player(s) == s.active
                && last != Some(key)
            {
                last = Some(key);
                starts.push(s.clone());
            }
        },
    );
    let judges = [
        SearchAgent::new(opts(shallow, seats[0])),
        SearchAgent::new(opts(shallow, seats[1])),
    ];
    let deeps = [
        SearchAgent::new(opts(deep, seats[0])),
        SearchAgent::new(opts(deep, seats[1])),
    ];
    starts
        .iter()
        .enumerate()
        .filter_map(|(k, st)| {
            let p = st.active;
            let row = judge(
                st,
                &judges[p],
                &deeps[p],
                seed.wrapping_mul(31).wrapping_add(k as u32),
            )?;
            let Json::Obj(mut items) = row else {
                return None;
            };
            let head: Vec<(String, Json)> = vec![
                ("game".into(), Json::Num(g as f64)),
                ("swap".into(), Json::Bool(swap)),
                ("seed".into(), Json::Num(seed as f64)),
                ("deck".into(), Json::Str(seats[p].name.clone())),
                ("oppDeck".into(), Json::Str(seats[1 - p].name.clone())),
            ];
            items.splice(0..0, head);
            Some(Json::Obj(items))
        })
        .collect()
}

pub fn main(argv: &[String]) -> Result<(), String> {
    let mut games = 10u32;
    let mut start = 0u32;
    let mut deck_list: Option<String> = None;
    let mut shallow_text = "{}".to_string();
    let mut deep_text = DEFAULT_DEEP.to_string();
    let mut out: Option<String> = None;
    let mut i = 0;
    while i < argv.len() {
        let value = || {
            argv.get(i + 1)
                .cloned()
                .ok_or(format!("{} の後に値が要ります", argv[i]))
        };
        let int = |s: String| {
            s.parse::<u32>()
                .map_err(|_| format!("0 以上の整数を渡します: {s}"))
        };
        match argv[i].as_str() {
            "--games" => games = int(value()?)?,
            "--start" => start = int(value()?)?,
            "--decks" => deck_list = Some(value()?),
            "--shallow" => shallow_text = value()?,
            "--deep" => deep_text = value()?,
            "--out" => out = Some(value()?),
            x => return Err(format!("知らない引数: {x}")),
        }
        i += 2;
    }
    let out = out.ok_or("--out に書き出すファイルを渡します")?;
    let decks: Vec<&'static Deck> = match deck_list {
        None => compare_decks(),
        Some(list) => list
            .split(',')
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(|name| read_deck(name).map(|d| &*Box::leak(Box::new(d))))
            .collect::<Result<_, _>>()?,
    };
    if decks.len() < 2 {
        return Err("デッキは 2 つ以上です".into());
    }
    let shallow = compare_options(&shallow_text).map_err(|e| format!("--shallow: {e}"))?;
    let deep = compare_options(&deep_text).map_err(|e| format!("--deep: {e}"))?;
    let t0 = Instant::now();
    // 同じ AI どうしの鏡の 2 試合は同じ試合なので、席を入れ替えない方だけ打つ
    let tasks: Vec<(u32, bool)> = (0..games).map(|k| (start + k, false)).collect();
    let results = parallel_map(
        &tasks,
        |&(g, swap), _| mine_game(&shallow, &deep, &decks, g, swap),
        |done, total, _, _| {
            if done % 10 == 0 || done == total {
                eprintln!("{done}/{total} 試合");
            }
        },
    );
    let mut f = std::fs::File::create(&out).map_err(|e| format!("{out}: {e}"))?;
    let (mut rows, mut differ, mut unread, mut missed_lethal) = (0, 0, 0, 0);
    for row in results.iter().flatten() {
        rows += 1;
        if row.get("sameFirst") == Some(&Json::Bool(false)) {
            differ += 1;
        }
        if row.get("shallowUnread") == Some(&Json::Bool(true)) {
            unread += 1;
        }
        if row.get("deepLethal") == Some(&Json::Bool(true))
            && row.get("shallowLethal") == Some(&Json::Bool(false))
        {
            missed_lethal += 1;
        }
        writeln!(f, "{}", row.stringify()).map_err(|e| format!("{out}: {e}"))?;
    }
    println!(
        "{} 試合・{rows} 局面: 最初の手が違う {differ}（うち deep が読み直さなかった手 {unread}）、shallow がリーサルを逃した {missed_lethal}。{:.0} 秒 → {out}",
        tasks.len(),
        seconds_since(t0)
    );
    Ok(())
}
