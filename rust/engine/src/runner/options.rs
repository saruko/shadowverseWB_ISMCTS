//! 設定の JSON（compare の A・B、rhino-compare の --opts）を探索 AI の設定にする。
//!
//! TypeScript 版と同じく、`"valueNet"` に学習した評価の補正のファイルを渡すと、重みをそのモデルの出発点にして補正を足す
//! （scripts/valueNetOption.ts）。TypeScript 版とともに消した実験用の項目（exhaustive 等）は、既定の値のときだけ受け付ける。

use super::deck_compare::load_deck;
use crate::ai::aidata::{weights_from, AI_DATA_JSON};
use crate::ai::determinize::{OppDeckPrior, PriorDeck};
use crate::ai::entitynet::{EntityNet, ETBIN_MAGIC};
use crate::ai::rhino::{rhino_pass_lethal, rhino_search_options, RHINO_POTENTIAL};
use crate::ai::rollout::RolloutOptions;
use crate::ai::search::{
    ExtraEval, MacroMctsOptions, MulliganMode, OpponentSearch, OwnNextSearch, ScoreTurnEnd,
    SearchOptions,
};
use crate::ai::valuenet::ValueNet;
use crate::json::Json;
use std::sync::{Arc, OnceLock};

fn ai_json(key: &str) -> &'static Json {
    static AI: OnceLock<Json> = OnceLock::new();
    AI.get_or_init(|| Json::parse(AI_DATA_JSON).expect("ai-data.json"))
        .get(key)
        .unwrap_or_else(|| panic!("ai-data.json に {key} がありません"))
}

/// 探索 AI の既定の重み SEARCH_WEIGHTS（項目の順番つき）
pub fn search_weights_json() -> &'static Json {
    ai_json("searchWeights")
}

/// 基準の重み DEFAULT_WEIGHTS（項目の順番つき）
pub fn default_weights_json() -> &'static Json {
    ai_json("defaultWeights")
}

/// 学習した評価の補正のモデルを探索の extraEval にする（valueNetExtraEval）
pub fn model_eval(net: Arc<ValueNet>) -> ExtraEval {
    Arc::new(move |s, p, phase| net.eval(s, p, phase))
}

/// 補正のモデルのファイルを読む（モデルと、その baseWeights の JSON）
pub fn load_model(path: &str) -> Result<(Arc<ValueNet>, Json), String> {
    model_with_base(ValueNet::load(path)?, path)
}

/// モデルと、その baseWeights の JSON（load_model の後半。読み込み済みのモデルから作る）
fn model_with_base(net: ValueNet, path: &str) -> Result<(Arc<ValueNet>, Json), String> {
    let base_text = serde_json::to_string(&net.base_weights)
        .map_err(|e| format!("{path} の baseWeights を変換できません: {e}"))?;
    let base = Json::parse(&base_text)?;
    let mut file = Json::Obj(Vec::new());
    file.set("baseWeights", base);
    Ok((Arc::new(net), file))
}

/// 学習した評価の補正のモデル（.json / .vnbin / .etbin）を読み込み、ExtraEval・baseWeights・(Policy付きなら)EntityNet を返す
fn load_eval_fn(path: &str) -> Result<(ExtraEval, Json, Option<Arc<EntityNet>>), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{path} を読めません: {e}"))?;
    if bytes.starts_with(ETBIN_MAGIC) {
        let net = Arc::new(EntityNet::from_etbin(&bytes).map_err(|e| format!("{path}: {e}"))?);
        let base_text = serde_json::to_string(&net.base_weights)
            .map_err(|e| format!("{path} の baseWeights を変換できません: {e}"))?;
        let base = Json::parse(&base_text)?;
        let pnet = if net.has_policy() {
            Some(net.clone())
        } else {
            None
        };
        let eval_fn: ExtraEval = Arc::new(move |s, p, phase| net.eval(s, p, phase));
        return Ok((eval_fn, base, pnet));
    }
    // 読んだ中身をそのまま使う（ファイルを読み直さない）
    let (net, file) = model_with_base(ValueNet::from_bytes(&bytes, path)?, path)?;
    let base = file
        .get("baseWeights")
        .cloned()
        .unwrap_or(Json::Obj(Vec::new()));
    Ok((model_eval(net), base, None))
}

/// 設定の JSON に `"valueNet"` があれば、学習した補正を入れた設定に直す（applyValueNetOption）。
/// 補正は設定の JSON では `"extraEval"` の関数（表示されない値）になり、その中身を 2 つ目に返す
pub fn apply_value_net(mut raw: Json) -> Result<(Json, Option<ExtraEval>), String> {
    if !raw.is_obj() {
        return Err("設定はオブジェクトの JSON で渡します".into());
    }
    match raw.take("valueNet") {
        None => Ok((raw, None)),
        Some(Json::Bool(false)) => {
            raw.set("extraEval", Json::Null);
            Ok((raw, None))
        }
        Some(Json::Str(path)) => {
            let (eval_fn, base, _) = load_eval_fn(&path)?;
            let extra = match raw.get("weights") {
                Some(w @ Json::Obj(_)) => w.clone(),
                _ => Json::Obj(Vec::new()),
            };
            raw.set(
                "weights",
                search_weights_json().spread(&base).spread(&extra),
            );
            raw.set("extraEval", Json::Func);
            Ok((raw, Some(eval_fn)))
        }
        Some(_) => Err("\"valueNet\" にはモデルのファイル名か false を渡します".into()),
    }
}

fn count(k: &str, v: &Json) -> Result<usize, String> {
    match v {
        Json::Num(x) if *x >= 0.0 && x.fract() == 0.0 => Ok(*x as usize),
        _ => Err(format!("\"{k}\" は 0 以上の整数: {}", v.stringify())),
    }
}

fn number(k: &str, v: &Json) -> Result<f64, String> {
    match v {
        Json::Num(x) => Ok(*x),
        _ => Err(format!("\"{k}\" は数: {}", v.stringify())),
    }
}

fn flag(k: &str, v: &Json) -> Result<bool, String> {
    match v {
        Json::Bool(b) => Ok(*b),
        _ => Err(format!("\"{k}\" は true か false: {}", v.stringify())),
    }
}

/// `"inferOppDeck"`: 相手のデッキの候補（OppDeckPrior）。null・false なら使わない。
/// 文字列ならデッキ（デフォルトデッキの名前かデッキのテキストファイル）をカンマで並べたもので、重みはすべて 1。
/// オブジェクトなら `{"decks": "a.txt,b.txt" または配列, "weights": [数…]（省けばすべて 1）, "eps": 0.05}`
fn opp_deck_prior(v: &Json) -> Result<Option<Arc<OppDeckPrior>>, String> {
    let k = "inferOppDeck";
    let names = |x: &Json| -> Result<Vec<String>, String> {
        match x {
            Json::Str(s) => Ok(s
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()),
            Json::Arr(xs) => xs
                .iter()
                .map(|x| match x {
                    Json::Str(s) => Ok(s.clone()),
                    _ => Err(format!("\"{k}.decks\" はデッキの名前の配列")),
                })
                .collect(),
            _ => Err(format!(
                "\"{k}.decks\" はデッキの名前（カンマ区切り）か配列"
            )),
        }
    };
    let (decks, weights, eps) = match v {
        Json::Null | Json::Bool(false) => return Ok(None),
        Json::Str(_) => (names(v)?, None, 0.05),
        Json::Obj(_) => (
            names(
                v.get("decks")
                    .ok_or(format!("\"{k}\" に \"decks\" が要ります"))?,
            )?,
            match v.get("weights") {
                None => None,
                Some(Json::Arr(xs)) => Some(
                    xs.iter()
                        .map(|x| number("inferOppDeck.weights", x))
                        .collect::<Result<Vec<f64>, String>>()?,
                ),
                Some(_) => return Err(format!("\"{k}.weights\" は数の配列")),
            },
            match v.get("eps") {
                None => 0.05,
                Some(x) => number("inferOppDeck.eps", x)?,
            },
        ),
        _ => {
            return Err(format!(
                "\"{k}\" はデッキの名前（カンマ区切り）かオブジェクト"
            ))
        }
    };
    if decks.is_empty() {
        return Err(format!("\"{k}\" のデッキが空です"));
    }
    if weights.as_ref().is_some_and(|w| w.len() != decks.len()) {
        return Err(format!("\"{k}.weights\" の数がデッキの数と違います"));
    }
    if !(0.0..=1.0).contains(&eps) {
        return Err(format!("\"{k}.eps\" は 0 以上 1 以下: {eps}"));
    }
    let decks = decks
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let d = load_deck(name)?;
            let w = weights.as_ref().map_or(1.0, |w| w[i]);
            Ok(PriorDeck::new(&d.name, &d.cards, w))
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(Some(Arc::new(OppDeckPrior { decks, eps })))
}

/// raw の項目で base を上書きした探索 AI の設定（`{ ...base, ...raw }`）。skip の項目は呼び出し側で扱う。
/// model は raw の `"extraEval"` が関数（学習した補正）のときの中身
pub fn search_options(
    raw: &Json,
    model: Option<&ExtraEval>,
    base: SearchOptions,
    skip: &[&str],
) -> Result<SearchOptions, String> {
    let Json::Obj(items) = raw else {
        return Err("設定はオブジェクトの JSON で渡します".into());
    };
    let mut o = base;
    for (k, v) in items {
        let k = k.as_str();
        if skip.contains(&k) {
            continue;
        }
        match k {
            "samples" => o.samples = count(k, v)?,
            "beamWidth" => o.beam_width = count(k, v)?,
            "maxDepth" => o.max_depth = count(k, v)?,
            "rescoreTop" => o.rescore_top = count(k, v)?,
            "planCandidates" => o.plan_candidates = count(k, v)?,
            "perFirst" => o.per_first = count(k, v)?,
            "oppHandSamples" => o.opp_hand_samples = count(k, v)?,
            "dangerRescore" => o.danger_rescore = count(k, v)?,
            "rescoreMix" => {
                let x = number(k, v)?;
                if !(0.0..=1.0).contains(&x) {
                    return Err(format!("\"rescoreMix\" は 0 以上 1 以下: {x}"));
                }
                o.rescore_mix = x;
            }
            "mulliganSamples" => o.mulligan_samples = count(k, v)?,
            "lethal" => o.lethal = flag(k, v)?,
            "mulliganStatic" => o.mulligan_static = flag(k, v)?,
            "mulliganNet" => o.mulligan_net = flag(k, v)?,
            "dedup" => o.dedup = flag(k, v)?,
            "sameHandOnce" => o.same_hand_once = flag(k, v)?,
            "chain" => o.chain = flag(k, v)?,
            "chainFuse" => o.chain_fuse = flag(k, v)?,
            "settleTrades" => o.settle_trades = flag(k, v)?,
            "dominance" => o.dominance = flag(k, v)?,
            "reusePlan" => o.reuse_plan = flag(k, v)?,
            "peekOppHand" => o.peek_opp_hand = flag(k, v)?,
            "beliefOppHand" => o.belief_opp_hand = flag(k, v)?,
            "inferOppDeck" => o.infer_opp_deck = opp_deck_prior(v)?,
            "mcts" => {
                o.mcts = match v {
                    Json::Null => None,
                    Json::Obj(_) => {
                        let def = MacroMctsOptions::default();
                        Some(MacroMctsOptions {
                            sims: match v.get("sims") {
                                None => def.sims,
                                Some(x) => count("mcts.sims", x)?,
                            },
                            root_k: match v.get("rootK") {
                                None => def.root_k,
                                Some(x) => count("mcts.rootK", x)?,
                            },
                            depth: match v.get("depth") {
                                None => def.depth,
                                Some(x) => count("mcts.depth", x)?,
                            },
                            opp_width: match v.get("oppWidth") {
                                None => def.opp_width,
                                Some(x) => count("mcts.oppWidth", x)?,
                            },
                            next_width: match v.get("nextWidth") {
                                None => def.next_width,
                                Some(x) => count("mcts.nextWidth", x)?,
                            },
                            opp2_width: match v.get("opp2Width") {
                                None => def.opp2_width,
                                Some(x) => count("mcts.opp2Width", x)?,
                            },
                            c_puct: match v.get("cPuct") {
                                None => def.c_puct,
                                Some(x) => number("mcts.cPuct", x)?,
                            },
                            depth1_mix: match v.get("depth1Mix") {
                                None => def.depth1_mix,
                                Some(x) => number("mcts.depth1Mix", x)?,
                            },
                            next_lethal: match v.get("nextLethal") {
                                None => def.next_lethal,
                                Some(x) => flag("mcts.nextLethal", x)?,
                            },
                        })
                    }
                    _ => {
                        return Err(format!(
                            "\"mcts\" は null かオブジェクト: {}",
                            v.stringify()
                        ))
                    }
                }
            }
            "rollout" => {
                o.rollout = match v {
                    Json::Null => None,
                    Json::Obj(items) => {
                        let mut ro = RolloutOptions::default();
                        for (k, v) in items {
                            let name = format!("rollout.{k}");
                            match k.as_str() {
                                "top" => ro.top = count(&name, v)?,
                                "games" => ro.games = count(&name, v)?,
                                "fromTurn" => ro.from_turn = count(&name, v)? as i32,
                                "margin" => ro.margin = count(&name, v)?,
                                "beamWidth" => ro.beam_width = count(&name, v)?,
                                _ => return Err(format!("未知の設定の項目: \"{name}\"")),
                            }
                        }
                        Some(ro)
                    }
                    _ => {
                        return Err(format!(
                            "\"rollout\" は null かオブジェクト: {}",
                            v.stringify()
                        ))
                    }
                }
            }
            "oppFuse" => o.opp_fuse = flag(k, v)?,
            "oppHandCommon" => o.opp_hand_common = flag(k, v)?,
            "reuseAgree" => o.reuse_agree = flag(k, v)?,
            "resampleDraws" => o.resample_draws = flag(k, v)?,
            "drawFirst" => o.draw_first = flag(k, v)?,
            "nextLethal" => o.next_lethal = number(k, v)?,
            "lethalWardBlocked" => o.lethal_ward_blocked = number(k, v)?,
            "lethalExpandChoices" => o.lethal_expand_choices = flag(k, v)?,
            "lethalExactStates" => o.lethal_exact_states = number(k, v)? as i64,
            "nextLethalRange" => o.next_lethal_range = Some(number(k, v)?),
            "passLethal" => o.pass_lethal = count(k, v)?,
            "beamPp" => o.beam_pp = number(k, v)?,
            "scoreTurnEnd" => {
                o.score_turn_end = match v {
                    Json::Str(s) if s == "none" => ScoreTurnEnd::None,
                    Json::Str(s) if s == "terminal" => ScoreTurnEnd::Terminal,
                    Json::Str(s) if s == "all" => ScoreTurnEnd::All,
                    _ => {
                        return Err(format!(
                            "\"scoreTurnEnd\" は none / terminal / all: {}",
                            v.stringify()
                        ))
                    }
                }
            }
            "mulligan" => {
                o.mulligan = match v {
                    Json::Str(s) if s == "model" => MulliganMode::Model,
                    Json::Str(s) if s == "weights" => MulliganMode::Weights,
                    Json::Str(s) if s == "cost" => MulliganMode::Cost,
                    Json::Str(s) if s == "sample" => MulliganMode::Sample,
                    _ => {
                        return Err(format!(
                            "\"mulligan\" は model / weights / cost / sample: {}",
                            v.stringify()
                        ))
                    }
                }
            }
            "opponentSearch" => {
                o.opponent_search = match v {
                    Json::Null => None,
                    Json::Obj(_) => {
                        for key in [v.get("beamWidth"), v.get("maxDepth")] {
                            if key.is_none() {
                                return Err(
                                    "\"opponentSearch\" には beamWidth と maxDepth を書きます"
                                        .into(),
                                );
                            }
                        }
                        Some(OpponentSearch {
                            beam_width: count(
                                "opponentSearch.beamWidth",
                                v.get("beamWidth").expect("beamWidth"),
                            )?,
                            max_depth: count(
                                "opponentSearch.maxDepth",
                                v.get("maxDepth").expect("maxDepth"),
                            )?,
                            extra_eval: match v.get("extraEval") {
                                None => false,
                                Some(x) => flag("opponentSearch.extraEval", x)?,
                            },
                        })
                    }
                    _ => {
                        return Err(format!(
                            "\"opponentSearch\" は null かオブジェクト: {}",
                            v.stringify()
                        ))
                    }
                }
            }
            "ownNext" => {
                o.own_next = match v {
                    Json::Null => None,
                    Json::Obj(_) => Some(OwnNextSearch {
                        beam_width: count(
                            "ownNext.beamWidth",
                            v.get("beamWidth")
                                .ok_or("\"ownNext\" には beamWidth を書きます")?,
                        )?,
                        max_depth: match v.get("maxDepth") {
                            None => 8,
                            Some(x) => count("ownNext.maxDepth", x)?,
                        },
                        mix: match v.get("mix") {
                            None => 1.0,
                            Some(Json::Num(x)) if (0.0..=1.0).contains(x) => *x,
                            Some(x) => {
                                return Err(format!(
                                    "\"ownNext.mix\" は 0〜1 の数: {}",
                                    x.stringify()
                                ))
                            }
                        },
                    }),
                    _ => {
                        return Err(format!(
                            "\"ownNext\" は null かオブジェクト: {}",
                            v.stringify()
                        ))
                    }
                }
            }
            "extraEval" => {
                o.extra_eval =
                    match v {
                        Json::Null => None,
                        Json::Func => Some(model.expect("学習した補正").clone()),
                        _ => return Err(
                            "\"extraEval\" は null だけを渡せます（補正は \"valueNet\" で渡す）"
                                .into(),
                        ),
                    }
            }
            "leafValueNet" => {
                match v {
                    Json::Null | Json::Bool(false) => {
                        o.leaf_extra_eval = None;
                        o.policy_prior = None;
                    }
                    Json::Str(path) => {
                        let (eval_fn, _, pnet) = load_eval_fn(path)?;
                        o.leaf_extra_eval = Some(eval_fn);
                        if pnet.is_some() {
                            o.policy_prior = pnet;
                        }
                    }
                    _ => {
                        return Err(
                            "\"leafValueNet\" にはモデルのファイル名か null/false を渡します"
                                .into(),
                        )
                    }
                };
            }
            "policyPriorMix" => {
                let x = number(k, v)?;
                if !(0.0..=1.0).contains(&x) {
                    return Err(format!("\"policyPriorMix\" は 0 以上 1 以下: {x}"));
                }
                o.policy_prior_mix = x;
            }
            "policyOnly" => o.policy_only = flag(k, v)?,
            "weights" => {
                o.weights = match v {
                    Json::Obj(_) => Some(Arc::new(weights_from(match v.to_value() {
                        serde_json::Value::Object(m) => m,
                        _ => unreachable!(),
                    })?)),
                    _ => {
                        return Err(format!(
                            "Rust 版では \"weights\" に {} は使えません",
                            v.stringify()
                        ))
                    }
                }
            }
            // TypeScript 版とともに消した実験用の項目（既定の値なら何もしない）
            "exhaustive" | "mulliganCards" if *v == Json::Null => {}
            "mulliganEvoBonus" if *v == Json::Num(0.0) => {}
            "reanimateGuard" if *v == Json::Bool(false) => {}
            "turn1ExtraPp" if *v == Json::Str("always".into()) => {}
            "exhaustive" | "mulliganCards" | "mulliganEvoBonus" | "reanimateGuard"
            | "turn1ExtraPp" => {
                return Err(format!(
                    "\"{k}\" は未対応です（TypeScript 版とともに消した実験用の項目）"
                ))
            }
            _ => return Err(format!("未知の設定の項目: \"{k}\"")),
        }
    }
    if o.policy_only && o.policy_prior.is_none() {
        return Err(
            "\"policyOnly\" には、Policy 付きの .etbin を \"leafValueNet\" で渡します".into(),
        );
    }
    Ok(o)
}

/// compare の設定（scripts/compare-main.ts の parseOptions）。
/// "weights": "default" で基準の重み、オブジェクトなら SEARCH_WEIGHTS のその項目だけを変える（"holdScale" は hold を何倍にするか）
pub fn compare_options(text: &str) -> Result<SearchOptions, String> {
    let (mut raw, model) = apply_value_net(Json::parse(text)?)?;
    match raw.get("weights") {
        Some(Json::Str(s)) if s == "default" => raw.set("weights", default_weights_json().clone()),
        Some(w @ Json::Obj(_)) => {
            let mut rest = w.clone();
            let scale = match rest.take("holdScale") {
                Some(Json::Num(x)) => x,
                _ => 1.0,
            };
            let hold = match search_weights_json().get("hold") {
                Some(Json::Obj(items)) => Json::Obj(
                    items
                        .iter()
                        .map(|(k, v)| (k.clone(), Json::Num(number(k, v).expect("hold") * scale)))
                        .collect(),
                ),
                _ => panic!("SEARCH_WEIGHTS に hold がありません"),
            };
            let merged = search_weights_json()
                .spread(&Json::Obj(vec![("hold".into(), hold)]))
                .spread(&rest);
            raw.set("weights", merged);
        }
        _ => {}
    }
    search_options(&raw, model.as_ref(), SearchOptions::default(), &[])
}

/// rhino-compare の --opts（"weights" のオブジェクトは SEARCH_WEIGHTS に重ねる）。表示用の JSON と学習した補正
pub fn rhino_compare_options(text: &str) -> Result<(Json, Option<ExtraEval>), String> {
    let (mut raw, model) = apply_value_net(Json::parse(text)?)?;
    if let Some(w @ Json::Obj(_)) = raw.get("weights") {
        let merged = search_weights_json().spread(w);
        raw.set("weights", merged);
    }
    Ok((raw, model))
}

/// リノセウス用 AI の設定（createRhinoAgent の options）。エルフの手番の探索の設定と、それ以外の探索の設定
pub fn rhino_options(
    raw: &Json,
    model: Option<&ExtraEval>,
) -> Result<(SearchOptions, SearchOptions), String> {
    let potential = match raw.get("potential") {
        None => RHINO_POTENTIAL,
        Some(v) => number("potential", v)?,
    };
    // extraEval を書かなければ探索 AI の既定の補正（data/value-net.json）
    let learned = match raw.get("extraEval") {
        None => SearchOptions::default().extra_eval,
        Some(Json::Null) => None,
        Some(Json::Func) => Some(model.expect("学習した補正").clone()),
        Some(v) => {
            return Err(format!(
                "\"extraEval\" は null だけを渡せます: {}",
                v.stringify()
            ))
        }
    };
    let mut search = search_options(
        raw,
        model,
        rhino_search_options(potential, learned.clone()),
        &["potential", "extraEval", "passLethalWard"],
    )?;
    // passLethal で選ぶ終局面に、守護への見積もりのダメージがこの値以上あることを求める
    if let Some(v) = raw.get("passLethalWard") {
        search.pass_lethal_search = Some(rhino_pass_lethal(number("passLethalWard", v)? as i32));
    }
    let plain = SearchOptions {
        extra_eval: learned,
        ..SearchOptions::default()
    };
    Ok((search, plain))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options() {
        let o = compare_options(
            r#"{"lethal":false,"beamWidth":16,"weights":{"myHand":0.8,"holdScale":2}}"#,
        )
        .unwrap();
        assert!(!o.lethal);
        assert_eq!(o.beam_width, 16);
        let w = o.weights.unwrap();
        assert_eq!(w.my_hand, 0.8);
        let base = crate::ai::aidata::ai_data();
        let k = base
            .search_weights
            .hold
            .iter()
            .position(|&x| x != 0.0)
            .expect("hold");
        assert_eq!(w.hold[k], base.search_weights.hold[k] * 2.0);
        assert!(compare_options(r#"{"nope":1}"#).is_err());
        assert!(o.rollout.is_none());
        let ro = compare_options(r#"{"rollout":{"games":16,"fromTurn":6}}"#)
            .unwrap()
            .rollout
            .unwrap();
        assert_eq!((ro.top, ro.games, ro.from_turn), (3, 16, 6));
        assert!(compare_options(r#"{"rollout":{"nope":1}}"#).is_err());
        assert_eq!(
            compare_options(r#"{"rescoreMix":0.25}"#)
                .unwrap()
                .rescore_mix,
            0.25
        );
        assert!(compare_options(r#"{"rescoreMix":1.5}"#).is_err());
        assert!(compare_options(r#"{"exhaustive":{"untilTurn":5,"maxStates":100}}"#).is_err());
        assert!(compare_options(r#"{"exhaustive":null,"valueNet":false}"#)
            .unwrap()
            .extra_eval
            .is_none());
        let (raw, _) = rhino_compare_options(r#"{"potential":0,"nextLethal":10}"#).unwrap();
        assert_eq!(raw.stringify(), r#"{"potential":0,"nextLethal":10}"#);
        let (search, plain) = rhino_options(&raw, None).unwrap();
        assert_eq!(search.next_lethal, 10.0);
        assert!(!search.lethal && search.extra_eval.is_some() && plain.extra_eval.is_some());
    }
}
