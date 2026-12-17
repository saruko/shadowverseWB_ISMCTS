//! 強さの物差し: 固定した相手との勝率を測り、版ごとに記録する。相手は 3 つ:
//!
//! - 物差し（`classic`）: 学習した補正を入れる前の探索 AI（2026-10-16 の search-classic）を凍結したもの
//! - 強い相手の物差し（`strong`）: 2026-10-22 の既定の探索 AI（補正 s2b・相手のターンを幅 16 で読む）を凍結したもの。
//!   補正は `yardstick/strong-1-net.json`（data/value-net.json の写し）から読む
//! - 凍結 bot の物差し（`bot`）: 2026-12-05 の貪欲法の AI（クラスごとに調整した重みの 1 手読み）を凍結したもの。
//!   計画書の「仕様凍結したルールベース bot」で、デッキはローテーション（第10弾環境）の 14 個（`yardstick/bot-1-decks`）。
//!   重みは `yardstick/bot-1-weights.json`（DEFAULT_WEIGHTS と data/ai-weights.json の写し）。組の 2 試合は別のシードで打つ。
//!   測る AI のマリガンは渡した設定のまま（ローテーションのデッキは、既定ならコスト 4 以上を返す）
//!
//!   svwb yardstick [--ref classic|strong|bot] [--opts '<設定JSON>'] [--games 1000] [--start 0] [--label 名前] [--record]
//!   svwb yardstick --ref bot --subject random [--games 500]   ランダムな AI を凍結 bot と打たせる（bot が弱すぎないかの確かめ）
//!   svwb yardstick fingerprint [--ref classic|strong|bot]
//!
//! 試合の組み方とシードは compare と同じ（同じデッキの組で席とデッキを入れ替えて 2 試合ずつ。--games 1000 で 2000 試合）。
//! 強い相手は組の 2 試合を同じシードで打つ（compare の既定の鏡。同じ AI どうしはちょうど 50%）。
//! 弱い相手は表を前と比べられるよう、組の 2 試合を別のシードで打つ（compare の --no-mirror）。
//! --opts は compare の設定と同じ形（`{}` で今の探索 AI の既定）。--record で `docs/yardstick.md` のその相手の表に 1 行足す。
//!
//! 相手の設定（`reference_options`・`strong_reference_options`）は、探索 AI の既定や SEARCH_WEIGHTS を変えても動かないよう、設定と重みをここに書き写してある。
//! それでもルール・カード能力・評価関数や探索のコード・マリガンのモデル等を変えると相手の手が変わるので、
//! 相手どうしの決まった試合の手順のハッシュ（指紋）を `FINGERPRINT`・`STRONG_FINGERPRINT` と比べる（tests/yardstick.rs と、--record の前）。
//! 指紋が変わったら、AI の変更が相手に漏れたのなら漏れた分をここに書き写して元に戻す。
//! ルールの修正などで戻せないなら版（`VERSION`・`STRONG_VERSION`）を上げて指紋を書き直し、表を新しく始める（違う版の行どうしは比べない）。

use super::compare::{compare_pair, compare_seed, compare_setup, pair_stats, play_compare_game};
use super::deck_compare::read_deck;
use super::options::{compare_options, model_eval};
use super::parallel::parallel_map;
use super::{compare_decks, fixed, seconds_since, Tally};
use crate::ai::aidata::{class_weights_json, weights_from, Weights};
use crate::ai::eval::EvalWeights;
use crate::ai::greedy::choose_greedy;
use crate::ai::rhino::deck_class_of;
use crate::ai::search::{MulliganMode, OpponentSearch, ScoreTurnEnd, SearchAgent, SearchOptions};
use crate::ai::valuenet::ValueNet;
use crate::ai::{Agent, RandomAgent, Rng};
use crate::canonical::{action_canon, fnv};
use crate::data::{ClassId, Deck};
use crate::sim::play_match;
use crate::state::{Action, GameState};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

/// 物差しの版（相手の手が変わって戻せないときに上げる。
/// 4: ルールを wiki に合わせた修正（docs/rules.md、2026-12-13。同名クレスト・エクストラPP の取り消し等）で相手の手が変わった）
pub const VERSION: u32 = 4;

/// 相手どうしの決まった試合（`fingerprint`）の手順のハッシュ
pub const FINGERPRINT: &str = "92ef20c3";

/// 強い相手の物差しの版（3: 2026-12-13 のルールの修正。VERSION の 4 と同じ）
pub const STRONG_VERSION: u32 = 3;

/// 強い相手どうしの決まった試合の手順のハッシュ
pub const STRONG_FINGERPRINT: &str = "19510887";

/// 凍結 bot の物差しの版（2: 2026-11-26 の能力調整（6 枚）で相手の手が変わった。デッキ・重みは 1 と同じ。2026-12-11。
/// 3: 連携の判定と変身後の攻撃のルールの修正と、融合先の公開（docs/rules.md、2026-12-12）で相手の手が変わった。
/// 4: 2026-12-13 のルールの修正。VERSION の 4 と同じ）
pub const BOT_VERSION: u32 = 4;

/// 凍結 bot どうしの決まった試合の手順のハッシュ（版 1 は 1cc64184、版 2 は df235da4、版 3 は e2684528。
/// 版 3 は融合先の公開を入れる前に一度 bf4a9d16 と書いたが、版 3 の行を測る前に書き直した）
pub const BOT_FINGERPRINT: &str = "138aae94";

/// 凍結 bot の重み（2026-12-05 の DEFAULT_WEIGHTS と data/ai-weights.json を書き写したもの）
const BOT_WEIGHTS: &str = include_str!("../../yardstick/bot-1-weights.json");

/// 相手の評価関数の重み（2026-10-16 の SEARCH_WEIGHTS を書き写したもの。2026-10-22 の SEARCH_WEIGHTS も同じなので、強い相手もこれを使う）
const REFERENCE_WEIGHTS: &str = r#"{"myHp":0.7,"oppHp":1,"attack":1,"defense":0.8,"followerBase":1,"tempAttack":0.3,"keywords":1,"amulet":1.5,"sigil":0.5,"sigilAmulet":1.5,"countdownDecay":0.8,"jeanneSync":0,"oppBoard":1.1,"myHand":0.6,"oppHand":0.3,"ep":1.5,"sep":5,"extraPp":1,"maxPp":8,"crest":3,"graveyard":0.05,"lethalRange":10,"lethalAttack":0.3,"fusionSet":3.6,"kuonReserve":8,"evoReserve":3,"sevoReserve":6,"kerberosReserve":0,"lastWords":1,"lastWordsSummon":0.5,"handStorm":0,"boostCard":1,"boost":0.2,"boostCap":5,"hold":{"90072110":0.6,"90072120":0.6,"90073110":1.2,"90073120":1.7999999999999998,"90073130":1.7999999999999998,"90074110":4.8},"doomed":0.3,"ppLeft":0,"extraPpExpiring":0,"passive":0}"#;

/// 物差しの相手の設定（2026-10-16 の search-classic を書き写したもの）。
/// `..SearchOptions::default()` を使わず全項目を書くので、項目が増えたらここで値を決める（既定を変えても相手は動かない）
pub fn reference_options() -> SearchOptions {
    SearchOptions {
        samples: 3,
        beam_width: 32,
        max_depth: 8,
        rescore_top: 4,
        lethal: true,
        lethal_ward_blocked: 0.0,
        lethal_expand_choices: false,
        lethal_exact_states: 0,
        allow: None,
        dedup: true,
        same_hand_once: true,
        chain: true,
        chain_fuse: false,
        score_turn_end: ScoreTurnEnd::All,
        mulligan: MulliganMode::Model,
        mulligan_samples: 100,
        mulligan_static: true,
        mulligan_net: true,
        settle_trades: true,
        dominance: true,
        reuse_plan: true,
        plan_candidates: 3,
        per_first: 0,
        next_lethal: 0.0,
        next_lethal_range: None,
        next_lethal_search: None,
        pass_lethal: 0,
        pass_lethal_search: None,
        beam_pp: 0.0,
        extra_eval: None,
        leaf_extra_eval: None,
        policy_prior: None,
        policy_prior_mix: 0.5,
        policy_only: false,
        opp_extra_eval: None,
        weights: Some(Arc::new(reference_weights())),
        opponent_search: None,
        own_next: None,
        opp_hand_samples: 1,
        opp_hand_common: false,
        peek_opp_hand: false,
        belief_opp_hand: false,
        keep_opp_public: false,
        infer_opp_deck: None,
        mcts: None,
        opp_fuse: false,
        danger_rescore: 0,
        rescore_mix: 0.0,
        reuse_agree: false,
        resample_draws: false,
        draw_first: false,
        record_reads: false,
        rollout: None,
    }
}

fn reference_weights() -> Weights {
    match serde_json::from_str(REFERENCE_WEIGHTS) {
        Ok(serde_json::Value::Object(m)) => weights_from(m).expect("物差しの重み"),
        _ => panic!("物差しの重みが読めません"),
    }
}

/// 強い相手の補正のファイル（2026-10-22 の data/value-net.json の写し。s2b）
pub fn strong_net_path() -> String {
    format!("{}/yardstick/strong-1-net.json", env!("CARGO_MANIFEST_DIR"))
}

/// 補正の計算は f32 化（2026-12-11）より前の f64 のまま（load_exact）。f32 化で相手の手が変わったので書き写して戻した
fn strong_net() -> Arc<ValueNet> {
    static NET: OnceLock<Arc<ValueNet>> = OnceLock::new();
    NET.get_or_init(|| {
        Arc::new(
            ValueNet::load_exact(&strong_net_path())
                .unwrap_or_else(|e| panic!("強い相手の補正: {e}")),
        )
    })
    .clone()
}

/// 強い相手の物差しの設定（2026-10-22 の探索 AI の既定を書き写したもの。補正は s2b の写し）。
/// reference_options と同じく全項目を書く
pub fn strong_reference_options() -> SearchOptions {
    SearchOptions {
        samples: 1,
        beam_width: 128,
        max_depth: 8,
        rescore_top: 4,
        lethal: true,
        lethal_ward_blocked: 1.0,
        lethal_expand_choices: true,
        lethal_exact_states: 20_000,
        allow: None,
        dedup: true,
        same_hand_once: true,
        chain: true,
        chain_fuse: false,
        score_turn_end: ScoreTurnEnd::All,
        mulligan: MulliganMode::Model,
        mulligan_samples: 100,
        mulligan_static: true,
        mulligan_net: true,
        settle_trades: true,
        dominance: true,
        reuse_plan: true,
        plan_candidates: 1,
        per_first: 0,
        next_lethal: 0.0,
        next_lethal_range: None,
        next_lethal_search: None,
        pass_lethal: 0,
        pass_lethal_search: None,
        beam_pp: 0.0,
        extra_eval: Some(model_eval(strong_net())),
        leaf_extra_eval: None,
        policy_prior: None,
        policy_prior_mix: 0.5,
        policy_only: false,
        opp_extra_eval: None,
        weights: Some(Arc::new(reference_weights())),
        opponent_search: Some(OpponentSearch {
            beam_width: 16,
            max_depth: 8,
            extra_eval: false,
        }),
        own_next: None,
        opp_hand_samples: 12,
        opp_hand_common: true,
        peek_opp_hand: false,
        belief_opp_hand: false,
        keep_opp_public: false,
        infer_opp_deck: None,
        mcts: None,
        opp_fuse: false,
        danger_rescore: 0,
        rescore_mix: 0.0,
        reuse_agree: false,
        resample_draws: false,
        draw_first: false,
        record_reads: false,
        rollout: None,
    }
}

/// 凍結 bot のクラスごとの重み（`{ ...default, ...classes[クラス] }`。クラスの分が無ければ default）
fn bot_weights(cls: ClassId) -> Weights {
    let v: serde_json::Value = serde_json::from_str(BOT_WEIGHTS).expect("凍結 bot の重み");
    let base = v["default"].as_object().expect("凍結 bot の重みの default");
    let w = match v["classes"].get(cls.name()).and_then(|c| c.as_object()) {
        Some(o) => class_weights_json(base, o),
        None => base.clone(),
    };
    weights_from(w).expect("凍結 bot の重み")
}

/// 凍結 bot（2026-12-05 の貪欲法の AI `TunedGreedyAgent` を書き写したもの。重みは `bot_weights`）
#[derive(Default)]
pub struct FrozenBot {
    weights: Vec<(ClassId, EvalWeights)>,
}

impl Agent for FrozenBot {
    fn choose_action(&mut self, state: &GameState, legal: &[Action], rng: &mut Rng) -> Action {
        let p = state
            .pending
            .as_ref()
            .map(|pd| pd.player())
            .unwrap_or(state.active);
        let cls = deck_class_of(state, p);
        let i = match self.weights.iter().position(|(c, _)| *c == cls) {
            Some(i) => i,
            None => {
                // 能力を失ったカードの数え方と、相手の公開された変更の当て直しは 2026-12-11 に足したが、
                // 凍結した bot は前のまま（デッキに能力を失わせるカード・スペルブーストがあり、手が変わりうる）
                self.weights.push((
                    cls,
                    EvalWeights::new(bot_weights(cls))
                        .without_ability_loss()
                        .without_public_info(),
                ));
                self.weights.len() - 1
            }
        };
        choose_greedy(state, legal, rng, false, &self.weights[i].1, false)
    }
}

/// 凍結 bot の物差しのデッキ（2026-12-05 の data/decks-rotation の写し。ファイル名の順）
fn bot_decks() -> Vec<&'static Deck> {
    static DECKS: OnceLock<Vec<&'static Deck>> = OnceLock::new();
    DECKS
        .get_or_init(|| {
            // 版 2（能力調整で上げた）もデッキは版 1 と同じ
            let dir = format!("{}/yardstick/bot-1-decks", env!("CARGO_MANIFEST_DIR"));
            let mut files: Vec<String> = std::fs::read_dir(&dir)
                .unwrap_or_else(|e| panic!("{dir} を読めません: {e}"))
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "txt"))
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            files.sort();
            files
                .iter()
                .map(|f| {
                    let d =
                        read_deck(f).unwrap_or_else(|e| panic!("凍結 bot の物差しのデッキ: {e}"));
                    &*Box::leak(Box::new(d))
                })
                .collect()
        })
        .clone()
}

/// 試合番号 g を、測る AI（探索 AI。subject が None ならランダムな AI）と凍結 bot で打つ
/// （席・デッキ・シードは compare の --no-mirror と同じ決め方）。測る AI のデッキ名と、勝ったか
fn play_bot_game(
    subject: Option<&SearchOptions>,
    decks: &[&'static Deck],
    g: u32,
    swap: bool,
) -> (String, bool) {
    let (a_seat, seats, seed) = compare_setup(decks, g, swap, false);
    let mut a: Box<dyn Agent> = match subject {
        Some(o) => Box::new(SearchAgent::new(o.clone())),
        None => Box::new(RandomAgent),
    };
    let mut b = FrozenBot::default();
    let mut agents: [&mut dyn Agent; 2] = if a_seat == 0 {
        [a.as_mut(), &mut b]
    } else {
        [&mut b, a.as_mut()]
    };
    let end = play_match(
        &mut agents,
        [&seats[0].cards, &seats[1].cards],
        seed,
        |_, _| {},
    );
    let winner = end
        .winner
        .unwrap_or_else(|| panic!("勝者がいません（試合 {g}）"));
    (seats[a_seat].name.clone(), winner == a_seat)
}

/// 物差しの相手
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reference {
    /// 学習した補正を入れる前の探索 AI（2026-10-16 の search-classic）
    Classic,
    /// 2026-10-22 の既定の探索 AI
    Strong,
    /// 2026-12-05 の貪欲法の AI（凍結 bot。デッキはローテーション）
    Bot,
}

impl Reference {
    pub fn parse(s: &str) -> Result<Reference, String> {
        match s {
            "classic" => Ok(Reference::Classic),
            "strong" => Ok(Reference::Strong),
            "bot" => Ok(Reference::Bot),
            _ => Err(format!("--ref は classic か strong か bot: {s}")),
        }
    }

    pub fn version(self) -> u32 {
        match self {
            Reference::Classic => VERSION,
            Reference::Strong => STRONG_VERSION,
            Reference::Bot => BOT_VERSION,
        }
    }

    /// 記録してある指紋
    pub fn recorded(self) -> &'static str {
        match self {
            Reference::Classic => FINGERPRINT,
            Reference::Strong => STRONG_FINGERPRINT,
            Reference::Bot => BOT_FINGERPRINT,
        }
    }

    /// 相手が探索 AI ならその設定（凍結 bot は None）
    pub fn search_options(self) -> Option<SearchOptions> {
        match self {
            Reference::Classic => Some(reference_options()),
            Reference::Strong => Some(strong_reference_options()),
            Reference::Bot => None,
        }
    }

    /// 相手の AI
    pub fn opponent(self) -> Box<dyn Agent> {
        match self.search_options() {
            Some(o) => Box::new(SearchAgent::new(o)),
            None => Box::new(FrozenBot::default()),
        }
    }

    /// 試合に使うデッキ
    pub fn decks(self) -> Vec<&'static Deck> {
        match self {
            Reference::Bot => bot_decks(),
            _ => compare_decks(),
        }
    }

    /// 組の 2 試合を同じシードで打つか
    pub fn mirror(self) -> bool {
        self == Reference::Strong
    }

    /// 表の節の名前（「物差し 2」等）
    pub fn title(self) -> String {
        match self {
            Reference::Classic => format!("物差し {VERSION}"),
            Reference::Strong => format!("強い相手の物差し {STRONG_VERSION}"),
            Reference::Bot => format!("凍結 bot の物差し {BOT_VERSION}"),
        }
    }
}

/// 相手どうしで、デッキの数だけの試合（試合 0〜6。凍結 bot は 0〜13）を席とデッキを入れ替えて打ち、手順と勝者のハッシュを返す
pub fn fingerprint_of(r: Reference) -> String {
    let decks = r.decks();
    let tasks: Vec<(u32, bool)> = (0..decks.len() as u32)
        .flat_map(|g| [(g, false), (g, true)])
        .collect();
    let lines = parallel_map(
        &tasks,
        |&(g, swap), _| {
            let (da, db) = compare_pair(&decks, g, swap);
            let mut a = r.opponent();
            let mut b = r.opponent();
            let mut log = Vec::new();
            let end = play_match(
                &mut [a.as_mut(), b.as_mut()],
                [&da.cards, &db.cards],
                compare_seed(g, swap, r.mirror()),
                |_, act| log.push(action_canon(act)),
            );
            format!("{g} {swap} {:?} {}", end.winner, fnv(&log.join(" ")))
        },
        |_, _, _, _| {},
    );
    fnv(&lines.join("\n"))
}

/// 物差し（classic）の指紋
pub fn fingerprint() -> String {
    fingerprint_of(Reference::Classic)
}

/// 表の列に使うデッキの短い名前
fn short_name(deck: &str) -> &str {
    const CLASSES: [&str; 7] = [
        "エルフ",
        "ロイヤル",
        "ウィッチ",
        "ドラゴン",
        "ナイトメア",
        "ビショップ",
        "ネメシス",
    ];
    CLASSES
        .iter()
        .find(|c| deck.ends_with(*c))
        .copied()
        .unwrap_or(deck)
}

fn doc_path() -> String {
    format!("{}/../../docs/yardstick.md", env!("CARGO_MANIFEST_DIR"))
}

/// コマンドの標準出力の 1 行目（失敗したら None）
fn command_line(cmd: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(cmd)
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Some(text.lines().next().unwrap_or("").trim().to_string())
}

/// 今のコミット（コミットしていない変更があれば末尾に "+"。記録の表の変更は数えない）
fn commit_label() -> String {
    let head = command_line("git", &["rev-parse", "--short=7", "HEAD"]).unwrap_or("?".into());
    let dirty = std::process::Command::new("git")
        .args([
            "status",
            "--porcelain",
            "--untracked-files=no",
            "--",
            ":/",
            ":(exclude,top)docs/yardstick.md",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false);
    if dirty {
        format!("{head}+")
    } else {
        head
    }
}

/// 表の見出し（この版の節を新しく始めるとき）
fn section_header(r: Reference, decks: &[String]) -> String {
    let mut cols = vec!["日付", "コミット", "名前", "設定", "勝率", "±", "試合"]
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
    // 凍結 bot の物差しは同じクラスのデッキが複数あるので、デッキの名前のまま
    cols.extend(decks.iter().map(|d| match r {
        Reference::Bot => d.clone(),
        _ => short_name(d).to_string(),
    }));
    cols.push("1 試合".into());
    format!(
        "## {}（指紋 {}）\n\n| {} |\n|{}\n",
        r.title(),
        r.recorded(),
        cols.join(" | "),
        " --- |".repeat(cols.len())
    )
}

/// 表の文書に 1 行足した文書。その相手のこの版の節があればその表の最後に、無ければ文書の最後に節を新しく始めて足す
fn with_row(text: &str, r: Reference, row: &str, decks: &[String]) -> String {
    let heading = format!("## {}（", r.title());
    let lines: Vec<&str> = text.lines().collect();
    if let Some(h) = lines.iter().position(|l| l.starts_with(&heading)) {
        let end = lines[h + 1..]
            .iter()
            .position(|l| l.starts_with("## "))
            .map_or(lines.len(), |k| h + 1 + k);
        let last_row = (h + 1..end)
            .rev()
            .find(|&i| lines[i].starts_with('|'))
            .unwrap_or(end - 1);
        let mut out: Vec<&str> = lines[..=last_row].to_vec();
        out.push(row);
        out.extend_from_slice(&lines[last_row + 1..]);
        return out.join("\n") + "\n";
    }
    let mut text = text.to_string();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    if !text.ends_with("\n\n") {
        text.push('\n');
    }
    text.push_str(&section_header(r, decks));
    text.push_str(row);
    text.push('\n');
    text
}

/// `docs/yardstick.md` に 1 行足す
fn record(r: Reference, row: &str, decks: &[String]) -> Result<(), String> {
    let path = doc_path();
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{path} を読めません: {e}"))?;
    std::fs::write(&path, with_row(&text, r, row, decks))
        .map_err(|e| format!("{path} に書けません: {e}"))
}

pub fn main(argv: &[String]) -> Result<(), String> {
    let mut r = Reference::Classic;
    let mut opts_text = "{}".to_string();
    let mut games = 1000u32;
    let mut start = 0u32;
    let mut label = String::new();
    let mut random = false;
    let mut write = false;
    let only_fingerprint = argv.first().map(|s| s.as_str()) == Some("fingerprint");
    let mut i = only_fingerprint as usize;
    while i < argv.len() {
        let value = |i: usize| {
            argv.get(i + 1)
                .cloned()
                .ok_or_else(|| format!("{} の値がありません", argv[i]))
        };
        let int = |s: String| {
            s.parse::<u32>()
                .map_err(|_| format!("0 以上の整数を渡します: {s}"))
        };
        match argv[i].as_str() {
            "--ref" => r = Reference::parse(&value(i)?)?,
            "--opts" if !only_fingerprint => opts_text = value(i)?,
            "--games" if !only_fingerprint => games = int(value(i)?)?,
            "--start" if !only_fingerprint => start = int(value(i)?)?,
            "--label" if !only_fingerprint => label = value(i)?,
            "--subject" if !only_fingerprint => {
                random = match value(i)?.as_str() {
                    "search" => false,
                    "random" => true,
                    s => return Err(format!("--subject は search か random: {s}")),
                }
            }
            "--record" if !only_fingerprint => {
                write = true;
                i += 1;
                continue;
            }
            a => return Err(format!("未知の引数: {a}")),
        }
        i += 2;
    }
    if only_fingerprint {
        let f = fingerprint_of(r);
        println!(
            "{} の指紋: {f}（記録してある指紋 {}）",
            r.title(),
            r.recorded()
        );
        return Ok(());
    }
    if games == 0 {
        return Err("--games は 1 以上".into());
    }
    if write && label.is_empty() {
        return Err("--record には --label で名前を付けます".into());
    }
    if random && r != Reference::Bot {
        return Err("--subject random は --ref bot のときだけ".into());
    }
    let subject_options = compare_options(&opts_text).map_err(|e| format!("--opts: {e}"))?;
    if random {
        opts_text = "random".into();
    }
    let decks = r.decks();
    if r != Reference::Bot && decks.len() != 7 {
        return Err("比較用のデッキは 7 つの想定です".into());
    }
    let fp = fingerprint_of(r);
    if fp != r.recorded() {
        let msg = format!(
            "{} の相手の手が変わっています（指紋 {fp}、記録してある指紋 {}）。src/runner/yardstick.rs の先頭の説明を見る",
            r.title(),
            r.recorded()
        );
        if write {
            return Err(msg);
        }
        eprintln!("注意: {msg}");
    }
    let reference = r.search_options();
    let subject = (!random).then_some(&subject_options);
    let mirror = r.mirror();
    let tasks: Vec<(u32, bool)> = (0..games)
        .flat_map(|k| [(start + k, false), (start + k, true)])
        .collect();
    let t0 = Instant::now();
    let results = parallel_map(
        &tasks,
        |&(g, swap), _| match &reference {
            Some(o) => play_compare_game(&subject_options, o, &decks, g, swap, mirror),
            None => play_bot_game(subject, &decks, g, swap),
        },
        |done, total, _, _| {
            if done % 200 == 0 || done == total {
                eprint!("\r{done}/{total}");
            }
        },
    );
    eprintln!();
    let n = results.len();
    let mut wins = 0;
    let mut per_deck = Tally::default();
    for d in &decks {
        per_deck.0.push((d.name.clone(), [0, 0]));
    }
    for (deck, won) in &results {
        wins += *won as u32;
        per_deck.add(deck, *won);
    }
    let p = wins as f64 / n as f64;
    // 鏡の組は 2 試合の結果が強く関係するので、組ごとの勝ち数のばらつきから標準誤差を出す（compare と同じ）
    let won: Vec<bool> = results.iter().map(|(_, w)| *w).collect();
    let (pairs, pair_se) = pair_stats(&tasks, &won);
    let se = if mirror {
        pair_se
    } else {
        (p * (1.0 - p) / n as f64).sqrt()
    };
    let secs = seconds_since(t0) / n as f64;
    println!(
        "{opts_text} vs {}: {wins}/{n} = {}%（標準誤差 ±{}）  {}s/試合",
        r.title(),
        fixed(p * 100.0, 1),
        fixed(se * 100.0, 1),
        fixed(secs, 2)
    );
    if mirror {
        println!(
            "組（同じシード）: 2 勝 {}・1 勝 {}・0 勝 {}",
            pairs[2], pairs[1], pairs[0]
        );
    }
    if r == Reference::Bot && !random {
        // 計画書の合格基準（段階1）: 1000 戦で、勝率の 95% 信頼区間の下限が 80% 超
        println!(
            "95% 信頼区間の下限: {}%（合格基準は 80% 超）",
            fixed((p - 1.96 * se) * 100.0, 1)
        );
    }
    println!("{}", per_deck.line());
    if write {
        let date = command_line("date", &["+%Y-%m-%d"]).unwrap_or("?".into());
        let last = start + games - 1;
        let mut cells = vec![
            date,
            commit_label(),
            label.replace('|', "\\|"),
            format!("`{}`", opts_text.replace('|', "\\|")),
            format!("**{}%**", fixed(p * 100.0, 1)),
            fixed(se * 100.0, 1),
            format!("{n}（g{start}〜{last}）"),
        ];
        cells.extend(
            per_deck
                .0
                .iter()
                .map(|(_, [w, t])| format!("{}%", fixed(*w as f64 / *t as f64 * 100.0, 1))),
        );
        cells.push(format!("{}秒", fixed(secs, 2)));
        let names: Vec<String> = decks.iter().map(|d| d.name.clone()).collect();
        record(r, &format!("| {} |", cells.join(" | ")), &names)?;
        println!("docs/yardstick.md に記録しました");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 今の版の両方の節がある文書
    fn doc() -> String {
        format!(
            "# 物差し\n\n## {}（指紋 x）\n\n| a |\n| --- |\n| 1 |\n\n## {}（指紋 y）\n\n| a |\n| --- |\n| 2 |\n",
            Reference::Classic.title(),
            Reference::Strong.title()
        )
    }

    #[test]
    fn adds_a_row_to_its_own_section() {
        let decks: Vec<String> = Vec::new();
        let doc = with_row(&doc(), Reference::Classic, "| 3 |", &decks);
        let next = format!("| 1 |\n| 3 |\n\n## {}", Reference::Strong.title());
        assert!(doc.contains(&next), "{doc}");
        let doc = with_row(&doc, Reference::Strong, "| 4 |", &decks);
        assert!(doc.ends_with("| 2 |\n| 4 |\n"), "{doc}");
    }

    #[test]
    fn starts_a_section_when_missing() {
        let decks = vec!["リノセウスエルフ".to_string()];
        let doc = with_row("# 物差し\n", Reference::Strong, "| 5 |", &decks);
        let heading = format!("# 物差し\n\n## {}（指紋 ", Reference::Strong.title());
        assert!(doc.starts_with(&heading), "{doc}");
        assert!(
            doc.contains("| 日付 | コミット | 名前 | 設定 | 勝率 | ± | 試合 | エルフ | 1 試合 |"),
            "{doc}"
        );
        assert!(doc.ends_with("| 5 |\n"), "{doc}");
    }
}
