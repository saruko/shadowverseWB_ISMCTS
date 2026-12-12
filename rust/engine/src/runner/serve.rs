//! 常駐思考サーバー（`svwb serve`）: 実機接続クライアント（知覚層・状態トラッカー・オーバーレイ/操作層）から
//! stdin/stdout の JSON Lines で局面を受け取り、厳密な合法手・状態遷移・最善手順（Thought）を返す。
//!
//! 使い方:
//!   svwb serve [--opts '<SearchOptions JSON>'] [--net <model.vnbin|.json>] [--seed <u32>]
//!
//! リクエスト（1 行 1 JSON）:
//!   {"cmd":"ping"}
//!   {"cmd":"create","decks":[[<カードID>…],[<カードID>…]],"seed":<u32?>}（試合を作る。マリガン前の局面を返す）
//!   {"cmd":"legal","state":<GameState>}
//!   {"cmd":"apply","state":<GameState>,"action":<Action>}
//!   {"cmd":"think","state":<GameState>,"seed":<u32?>,"topK":<usize?>,"includeRoots":<bool?>}

use crate::ai::search::{ScoreParts, SearchAgent};
use crate::ai::{Agent, Rng};
use crate::data::{data, CardIdx};
use crate::game::{acting_player, create_game};
use crate::json::Json;
use crate::runner::options::compare_options;
use crate::state::Action;
use crate::state_json::{action_from_json, action_to_json, state_from_json, state_to_json};
use crate::{apply_legal, is_legal, legal_actions};
use std::io::{self, BufRead, Write};
use std::time::Instant;

fn ok_err(msg: impl Into<String>) -> Json {
    Json::Obj(vec![
        ("ok".into(), Json::Bool(false)),
        ("error".into(), Json::Str(msg.into())),
    ])
}

fn parts_json(p: &ScoreParts) -> Json {
    Json::Obj(vec![
        ("total".into(), Json::Num(p.total)),
        ("eval".into(), Json::Num(p.eval)),
        ("extra".into(), Json::Num(p.extra)),
    ])
}

fn actions_json(actions: &[Action]) -> Json {
    Json::Arr(actions.iter().map(action_to_json).collect())
}

fn req_u32(req: &Json, key: &str, default: u32) -> Result<u32, String> {
    match req.get(key) {
        None | Some(Json::Null) => Ok(default),
        Some(Json::Num(x)) if *x >= 0.0 && *x <= u32::MAX as f64 && x.fract() == 0.0 => {
            Ok(*x as u32)
        }
        Some(v) => Err(format!("{key} は 0 以上の整数: {}", v.stringify())),
    }
}

fn req_usize(req: &Json, key: &str) -> Result<Option<usize>, String> {
    match req.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Num(x)) if *x >= 0.0 && x.fract() == 0.0 => Ok(Some(*x as usize)),
        Some(v) => Err(format!("{key} は 0 以上の整数: {}", v.stringify())),
    }
}

fn req_bool(req: &Json, key: &str, default: bool) -> Result<bool, String> {
    match req.get(key) {
        None | Some(Json::Null) => Ok(default),
        Some(Json::Bool(b)) => Ok(*b),
        Some(v) => Err(format!("{key} は真偽値: {}", v.stringify())),
    }
}

fn dispatch(agent: &mut SearchAgent, default_seed: u32, req: &Json) -> Result<Json, String> {
    let cmd = match req.get("cmd") {
        Some(Json::Str(s)) => s.as_str(),
        _ => return Err("要求に文字列の cmd がありません".into()),
    };
    match cmd {
        "ping" => Ok(Json::Obj(vec![
            ("ok".into(), Json::Bool(true)),
            ("cmd".into(), Json::Str("ping".into())),
        ])),
        "create" => {
            let Some(Json::Arr(decks)) = req.get("decks") else {
                return Err("create には decks（2 つのカードIDの配列）が必要です".into());
            };
            let ids = |d: &Json| -> Result<Vec<CardIdx>, String> {
                let Json::Arr(xs) = d else {
                    return Err("decks の要素はカードIDの配列".into());
                };
                xs.iter()
                    .map(|x| match x {
                        Json::Str(id) => data()
                            .card_by_id
                            .get(id)
                            .copied()
                            .ok_or_else(|| format!("未知のカードID: {id}")),
                        _ => Err(format!("カードIDは文字列: {}", x.stringify())),
                    })
                    .collect()
            };
            let [d0, d1] = decks.as_slice() else {
                return Err("decks は 2 つ".into());
            };
            let (d0, d1) = (ids(d0)?, ids(d1)?);
            let st = create_game([&d0, &d1], req_u32(req, "seed", default_seed)?);
            Ok(Json::Obj(vec![
                ("ok".into(), Json::Bool(true)),
                ("state".into(), state_to_json(&st)),
            ]))
        }
        "legal" => {
            let st_json = req
                .get("state")
                .ok_or_else(|| "legal には state が必要です".to_string())?;
            let st = state_from_json(st_json)?;
            let legal = legal_actions(&st);
            Ok(Json::Obj(vec![
                ("ok".into(), Json::Bool(true)),
                ("legal".into(), actions_json(&legal)),
            ]))
        }
        "apply" => {
            let st_json = req
                .get("state")
                .ok_or_else(|| "apply には state が必要です".to_string())?;
            let act_json = req
                .get("action")
                .ok_or_else(|| "apply には action が必要です".to_string())?;
            let st = state_from_json(st_json)?;
            let act = action_from_json(act_json)?;
            if !is_legal(&st, &act) {
                return Err(format!(
                    "不正な行動です: {}",
                    action_to_json(&act).stringify()
                ));
            }
            let next = apply_legal(&st, &act);
            let next_legal = legal_actions(&next);
            Ok(Json::Obj(vec![
                ("ok".into(), Json::Bool(true)),
                ("state".into(), state_to_json(&next)),
                ("legal".into(), actions_json(&next_legal)),
            ]))
        }
        "think" => {
            let st_json = req
                .get("state")
                .ok_or_else(|| "think には state が必要です".to_string())?;
            let st = state_from_json(st_json)?;
            let legal = legal_actions(&st);
            if legal.is_empty() {
                return Err("合法手がありません（試合終了済み）".into());
            }
            let seed = req_u32(req, "seed", default_seed)?;
            let top_k = req_usize(req, "topK")?;
            let include_roots = req_bool(req, "includeRoots", false)?;
            let player = acting_player(&st);
            let mut rng = Rng::new(seed);
            let t0 = Instant::now();

            let (chosen, lethal, steps, candidates_json, roots_json) =
                match agent.think_with(&st, &legal, &mut rng, None) {
                    Some(t) => {
                        let chosen = t.chosen.clone();
                        let lethal = t.lethal.as_ref().map(action_to_json).unwrap_or(Json::Null);
                        let steps = t
                            .candidates
                            .iter()
                            .find(|c| c.action == chosen)
                            .map(|c| c.steps.clone())
                            .unwrap_or_else(|| vec![chosen.clone()]);
                        let limit = top_k.unwrap_or(t.candidates.len());
                        let cands = t
                            .candidates
                            .iter()
                            .take(limit)
                            .map(|c| {
                                Json::Obj(vec![
                                    ("action".into(), action_to_json(&c.action)),
                                    ("sample".into(), Json::Num(c.sample as f64)),
                                    ("steps".into(), actions_json(&c.steps)),
                                    ("turnEnd".into(), parts_json(&c.turn_end)),
                                    (
                                        "read".into(),
                                        c.read.as_ref().map(parts_json).unwrap_or(Json::Null),
                                    ),
                                    ("readCount".into(), Json::Num(c.read_count as f64)),
                                    ("value".into(), c.value.map(Json::Num).unwrap_or(Json::Null)),
                                    ("legal".into(), Json::Bool(c.legal)),
                                ])
                            })
                            .collect();
                        let roots = if include_roots {
                            Some(Json::Arr(t.roots.iter().map(state_to_json).collect()))
                        } else {
                            None
                        };
                        (chosen, lethal, steps, Json::Arr(cands), roots)
                    }
                    None => {
                        // マリガンや合法手が 1 手のみのときは choose_action にフォールバック
                        let chosen = agent.choose_action(&st, &legal, &mut rng);
                        let steps = vec![chosen.clone()];
                        (chosen, Json::Null, steps, Json::Arr(Vec::new()), None)
                    }
                };

            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let mut fields = vec![
                ("ok".into(), Json::Bool(true)),
                ("elapsedMs".into(), Json::Num(elapsed_ms)),
                ("player".into(), Json::Num(player as f64)),
                ("chosen".into(), action_to_json(&chosen)),
                ("lethal".into(), lethal),
                ("steps".into(), actions_json(&steps)),
                ("candidates".into(), candidates_json),
            ];
            if let Some(roots) = roots_json {
                fields.push(("roots".into(), roots));
            }
            Ok(Json::Obj(fields))
        }
        other => Err(format!("未知の cmd です: \"{other}\"")),
    }
}

/// 1 行分の JSON リクエストを処理し、レスポンス JSON を返す（エラー時もプロセスを落とさない）
pub fn handle_line(agent: &mut SearchAgent, default_seed: u32, line: &str) -> Json {
    let req = match Json::parse(line) {
        Ok(v) => v,
        Err(e) => return ok_err(format!("JSON の解釈に失敗: {e}")),
    };
    match dispatch(agent, default_seed, &req) {
        Ok(v) => v,
        Err(e) => ok_err(e),
    }
}

pub fn main(args: &[String]) -> Result<(), String> {
    let mut opts_text = "{}".to_string();
    let mut net_path: Option<String> = None;
    let mut default_seed: u32 = 1;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--opts" => {
                i += 1;
                opts_text = args
                    .get(i)
                    .ok_or_else(|| "--opts の後に JSON を渡してください".to_string())?
                    .clone();
            }
            "--net" => {
                i += 1;
                net_path = Some(
                    args.get(i)
                        .ok_or_else(|| "--net の後にモデルパスを渡してください".to_string())?
                        .clone(),
                );
            }
            "--seed" => {
                i += 1;
                let s = args
                    .get(i)
                    .ok_or_else(|| "--seed の後に整数を渡してください".to_string())?;
                default_seed = s
                    .parse::<u32>()
                    .map_err(|_| format!("--seed は 0 以上の整数: {s}"))?;
            }
            other => {
                return Err(format!(
                    "未知の引数: {other}（使い方: svwb serve [--opts '<JSON>'] [--net <path>] [--seed <u32>]）"
                ));
            }
        }
        i += 1;
    }

    if let Some(path) = net_path {
        let mut raw = Json::parse(&opts_text)?;
        if !raw.is_obj() {
            return Err("--opts はオブジェクトの JSON で渡します".into());
        }
        raw.set("valueNet", Json::Str(path));
        opts_text = raw.stringify();
    }

    let opts = compare_options(&opts_text)?;
    let mut agent = SearchAgent::new(opts);

    eprintln!("svwb serve ready");

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| format!("stdin の読み込みに失敗: {e}"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = handle_line(&mut agent, default_seed, trimmed);
        writeln!(out, "{}", resp.stringify())
            .map_err(|e| format!("stdout の書き込みに失敗: {e}"))?;
        out.flush()
            .map_err(|e| format!("stdout のフラッシュに失敗: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::search::SearchOptions;
    use crate::sim::play_random;

    #[test]
    fn serve_ping_and_error() {
        let mut agent = SearchAgent::new(SearchOptions::default());
        let pong = handle_line(&mut agent, 1, r#"{"cmd":"ping"}"#);
        assert_eq!(pong.get("ok"), Some(&Json::Bool(true)));
        assert_eq!(pong.get("cmd"), Some(&Json::Str("ping".into())));

        let bad = handle_line(&mut agent, 1, r#"{"cmd":"unknown"}"#);
        assert_eq!(bad.get("ok"), Some(&Json::Bool(false)));
        assert!(bad.get("error").is_some());
    }

    #[test]
    fn serve_legal_think_and_apply_roundtrip() {
        let mut captured = None;
        play_random(0, false, |step, s, legal| {
            if step == 10 && !legal.is_empty() && captured.is_none() {
                captured = Some(s.clone());
            }
        });
        let st = captured.expect("テスト局面が取得できませんでした");
        let st_str = state_to_json(&st).stringify();

        let mut agent = SearchAgent::new(SearchOptions {
            samples: 2,
            beam_width: 4,
            ..SearchOptions::default()
        });

        let think_req = format!(r#"{{"cmd":"think","state":{st_str},"seed":42,"topK":3}}"#);
        let think_resp = handle_line(&mut agent, 1, &think_req);
        assert_eq!(think_resp.get("ok"), Some(&Json::Bool(true)));
        let chosen = think_resp.get("chosen").expect("chosen がありません");
        assert!(think_resp.get("steps").is_some());
        assert!(think_resp.get("roots").is_none());

        let apply_req = format!(
            r#"{{"cmd":"apply","state":{st_str},"action":{}}}"#,
            chosen.stringify()
        );
        let apply_resp = handle_line(&mut agent, 1, &apply_req);
        assert_eq!(apply_resp.get("ok"), Some(&Json::Bool(true)));
        assert!(apply_resp.get("state").is_some());
        assert!(apply_resp.get("legal").is_some());
    }
}
