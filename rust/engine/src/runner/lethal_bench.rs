//! リーサルの問題集（2026-12-11）。全探索（exact_lethal）を正解にして、AI がリーサルを取れるかを測る。
//!
//!   svwb lethal-bench collect --games N [--start S] [--decks <デッキ>,…] [--play '<設定>'] [--states 200000] --out 問題.jsonl
//!   svwb lethal-bench solve --in 問題.jsonl [--opts '<設定>'] [--fail 解けなかった問題.jsonl]
//!
//! collect: compare と同じ組み方で `--play`（既定 `{}`）どうしの試合を打ち（同じ AI どうしなので、席を入れ替えた鏡の 2 試合は同じ試合になる。試合番号ごとに 1 試合）、
//! 各プレイヤーのターンの最初の手番の局面で、乱数に依らない手だけの全探索（`sure_lethal_options`、局面数の上限 `--states`）が
//! 相手リーダーを倒しきる手順を見つけたものを、1 問 1 行で書く（局面の JSON・全探索の手順・相手の体力）。
//! 実際の局面（自分の手札・山札も本物）で探すので、相手の伏せた情報は使わない（自分のターンの中で相手の手札は効かない）。
//! solve: 問題ごとに `--opts`（既定 `{}`）の探索 AI でそのターンを打ち、ターンの終わりまでに勝てば「解けた」。
//! 問題集のファイルを固定すれば、AI の版どうしを同じ問題で比べられる（カードの能力が変わったら集め直す）。

use super::compare::compare_setup;
use super::deck_compare::read_deck;
use super::options::compare_options;
use super::parallel::parallel_map;
use super::{compare_decks, seconds_since, Tally};
use crate::ai::exact_lethal::{reset_exact_lethal_cache, search_exact_lethal, sure_lethal_options};
use crate::ai::lethal::reset_lethal;
use crate::ai::search::{MulliganMode, SearchAgent, SearchOptions};
use crate::ai::{Agent, Rng};
use crate::data::{data, Deck};
use crate::game::{acting_player, apply_action, legal_actions};
use crate::json::Json;
use crate::sim::play_match;
use crate::state::{GameState, Phase};
use crate::state_json::{action_to_json, state_from_json, state_to_json};
use std::io::Write;
use std::time::Instant;

/// 引数を `--名前 値` の組で読む
fn flags(argv: &[String]) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        let k = argv[i].clone();
        if !k.starts_with("--") {
            return Err(format!("知らない引数: {k}"));
        }
        let v = argv
            .get(i + 1)
            .cloned()
            .ok_or(format!("{k} の後に値が要ります"))?;
        out.push((k, v));
        i += 2;
    }
    Ok(out)
}

fn int(s: &str) -> Result<u32, String> {
    s.parse::<u32>()
        .map_err(|_| format!("0 以上の整数を渡します: {s}"))
}

/// デフォルトデッキと違うデッキのマリガンは、返し方ごとに引き直しを試して選ぶ（compare と同じ）
fn for_deck(o: &SearchOptions, d: &Deck) -> SearchOptions {
    let mut o = o.clone();
    if !data().decks.iter().any(|x| x.cards == d.cards) {
        o.mulligan = MulliganMode::Sample;
    }
    o
}

/// 試合番号 g（swap）を play どうしで打ち、全探索でリーサルのあったターンの最初の局面を問題にする
fn collect_game(
    play: &SearchOptions,
    decks: &[&'static Deck],
    g: u32,
    swap: bool,
    states: i64,
) -> Vec<Json> {
    let (_, seats, seed) = compare_setup(decks, g, swap, true);
    let mut a0 = SearchAgent::new(for_deck(play, seats[0]));
    let mut a1 = SearchAgent::new(for_deck(play, seats[1]));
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
    let opts = sure_lethal_options(states);
    starts
        .iter()
        .filter_map(|st| {
            let p = st.active;
            reset_exact_lethal_cache();
            let line = search_exact_lethal(st, p, &opts)?;
            let head: Vec<(String, Json)> = vec![
                ("game".into(), Json::Num(g as f64)),
                ("swap".into(), Json::Bool(swap)),
                ("seed".into(), Json::Num(seed as f64)),
                ("player".into(), Json::Num(p as f64)),
                ("turn".into(), Json::Num(st.turn as f64)),
                ("deck".into(), Json::Str(seats[p].name.clone())),
                ("oppDeck".into(), Json::Str(seats[1 - p].name.clone())),
                (
                    "oppHp".into(),
                    Json::Num(st.players[1 - p].leader_hp as f64),
                ),
                ("lineLength".into(), Json::Num(line.len() as f64)),
                (
                    "line".into(),
                    Json::Arr(line.iter().map(action_to_json).collect()),
                ),
                ("state".into(), state_to_json(st)),
            ];
            Some(Json::Obj(head))
        })
        .collect()
}

/// 問題の局面から opts の AI でそのターンを打ち、ターンの終わりまでに勝ったか
fn solve_one(opts: &SearchOptions, st: &GameState, seed: u32) -> bool {
    let p = st.active;
    let mut agent = SearchAgent::new(opts.clone());
    let mut rng = Rng::new(seed);
    let mut s = st.clone();
    reset_exact_lethal_cache();
    reset_lethal();
    let mut steps = 0;
    while s.phase == Phase::Main && s.active == p && s.winner.is_none() && steps < 300 {
        let legal = legal_actions(&s);
        if legal.is_empty() {
            break;
        }
        let a = agent.choose_action(&s, &legal, &mut rng);
        s = apply_action(&s, &a);
        steps += 1;
    }
    s.winner == Some(p)
}

fn collect(argv: &[String]) -> Result<(), String> {
    let mut games = 50u32;
    let mut start = 0u32;
    let mut deck_list: Option<String> = None;
    let mut play_text = "{}".to_string();
    let mut states = 200_000i64;
    let mut out: Option<String> = None;
    for (k, v) in flags(argv)? {
        match k.as_str() {
            "--games" => games = int(&v)?,
            "--start" => start = int(&v)?,
            "--decks" => deck_list = Some(v),
            "--play" => play_text = v,
            "--states" => states = int(&v)? as i64,
            "--out" => out = Some(v),
            _ => return Err(format!("知らない引数: {k}")),
        }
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
    let play = compare_options(&play_text).map_err(|e| format!("--play: {e}"))?;
    let t0 = Instant::now();
    // 同じ AI どうしの鏡の 2 試合は同じ試合なので、席を入れ替えない方だけ打つ
    let tasks: Vec<(u32, bool)> = (0..games).map(|k| (start + k, false)).collect();
    let results = parallel_map(
        &tasks,
        |&(g, swap), _| collect_game(&play, &decks, g, swap, states),
        |done, total, _, _| {
            if done % 20 == 0 || done == total {
                eprintln!("{done}/{total} 試合");
            }
        },
    );
    let mut f = std::fs::File::create(&out).map_err(|e| format!("{out}: {e}"))?;
    let mut n = 0;
    for row in results.iter().flatten() {
        n += 1;
        writeln!(f, "{}", row.stringify()).map_err(|e| format!("{out}: {e}"))?;
    }
    println!(
        "{} 試合から {n} 問（全探索の局面数の上限 {states}）。{:.0} 秒 → {out}",
        tasks.len(),
        seconds_since(t0)
    );
    Ok(())
}

fn solve(argv: &[String]) -> Result<(), String> {
    let mut input: Option<String> = None;
    let mut opts_text = "{}".to_string();
    let mut fail: Option<String> = None;
    for (k, v) in flags(argv)? {
        match k.as_str() {
            "--in" => input = Some(v),
            "--opts" => opts_text = v,
            "--fail" => fail = Some(v),
            _ => return Err(format!("知らない引数: {k}")),
        }
    }
    let input = input.ok_or("--in に問題集のファイルを渡します")?;
    let text = std::fs::read_to_string(&input).map_err(|e| format!("{input}: {e}"))?;
    let rows: Vec<Json> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(Json::parse)
        .collect::<Result<_, _>>()?;
    // 局面（GameState）はスレッドをまたげないので、問題は JSON のまま配って各スレッドで読む
    for r in &rows {
        state_from_json(r.get("state").ok_or("state がありません")?)?;
    }
    let deck_of = |r: &Json| match r.get("deck") {
        Some(Json::Str(s)) => s.clone(),
        _ => String::new(),
    };
    let opts = compare_options(&opts_text).map_err(|e| format!("--opts: {e}"))?;
    let t0 = Instant::now();
    let solved = parallel_map(
        &rows,
        |r, i| {
            let st = state_from_json(r.get("state").expect("state")).expect("局面");
            let seed = match r.get("seed") {
                Some(Json::Num(x)) => *x as u32,
                _ => 0,
            };
            solve_one(&opts, &st, seed.wrapping_add(i as u32))
        },
        |_, _, _, _| {},
    );
    let n = rows.len();
    let k = solved.iter().filter(|&&x| x).count();
    let mut per_deck = Tally::default();
    for (r, &ok) in rows.iter().zip(&solved) {
        per_deck.add(&deck_of(r), ok);
    }
    println!(
        "{opts_text}: {k}/{n} = {:.1}% を解いた（{:.2} 秒/問）",
        if n == 0 {
            0.0
        } else {
            k as f64 * 100.0 / n as f64
        },
        seconds_since(t0) / n.max(1) as f64
    );
    println!("{}", per_deck.line());
    if let Some(path) = fail {
        let mut f = std::fs::File::create(&path).map_err(|e| format!("{path}: {e}"))?;
        for (r, &ok) in rows.iter().zip(&solved) {
            if !ok {
                writeln!(f, "{}", r.stringify()).map_err(|e| format!("{path}: {e}"))?;
            }
        }
    }
    Ok(())
}

pub fn main(argv: &[String]) -> Result<(), String> {
    match argv.first().map(|s| s.as_str()) {
        Some("collect") => collect(&argv[1..]),
        Some("solve") => solve(&argv[1..]),
        _ => Err("使い方: svwb lethal-bench collect … | solve …（runner/lethal_bench.rs）".into()),
    }
}
