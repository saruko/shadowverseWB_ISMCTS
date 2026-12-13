//! ゲーム状態の型と、状態の参照・変更の基本操作（src/engine/types.ts・state.ts・rng.ts の移植）。
//! 複製は `Clone`（TypeScript 版の cloneState）。能力のデータは `'static` の参照で共有する。

use crate::data::*;
use std::collections::VecDeque;
use std::fmt;
use std::ops::Deref;
use std::rc::Rc;

/// 書き換えるときだけ複製する列。探索は局面を 1 手ごとに複製するが、ほとんどの列はその手で変わらないので、
/// 複製では中身を共有し（参照を数えるだけ）、書き換える側が `make_mut` で自分の分を複製する。
/// 読むときは `Vec` と同じ（`Deref`）。中身の比べ方・表示も `Vec` と同じ
#[derive(Clone, PartialEq)]
pub struct Shared<T>(Rc<Vec<T>>);

impl<T> Default for Shared<T> {
    fn default() -> Shared<T> {
        Shared(Rc::new(Vec::new()))
    }
}

impl<T> Deref for Shared<T> {
    type Target = Vec<T>;
    #[inline]
    fn deref(&self) -> &Vec<T> {
        &self.0
    }
}

impl<T: Clone> Shared<T> {
    /// 書き換える（ほかの局面と共有していれば、先に自分の分を複製する）
    #[inline]
    pub fn make_mut(&mut self) -> &mut Vec<T> {
        if Rc::get_mut(&mut self.0).is_none() {
            self.unshare();
        }
        Rc::get_mut(&mut self.0).unwrap()
    }
    /// 共有をやめて自分の分を作る。直後に足すことが多いので、少し余裕を持たせる
    #[cold]
    #[inline(never)]
    fn unshare(&mut self) {
        let mut v = Vec::with_capacity(self.0.len() + 2);
        v.extend_from_slice(&self.0);
        self.0 = Rc::new(v);
    }
    /// 空にする（共有していれば、複製せずに新しい空のものにする）
    pub fn clear(&mut self) {
        if self.0.is_empty() {
            return;
        }
        match Rc::get_mut(&mut self.0) {
            Some(v) => v.clear(),
            None => self.0 = Rc::new(Vec::new()),
        }
    }
    /// 中身の Vec（共有していなければそのまま、していれば複製）
    pub fn into_vec(self) -> Vec<T> {
        Rc::unwrap_or_clone(self.0)
    }
}

impl<T> From<Vec<T>> for Shared<T> {
    fn from(v: Vec<T>) -> Shared<T> {
        Shared(Rc::new(v))
    }
}

impl<T> FromIterator<T> for Shared<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Shared<T> {
        Shared(Rc::new(iter.into_iter().collect()))
    }
}

impl<'a, T> IntoIterator for &'a Shared<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> std::slice::Iter<'a, T> {
        self.0.iter()
    }
}

impl<T: fmt::Debug> fmt::Debug for Shared<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

pub type Iid = i32;
pub type PlayerIndex = usize;

pub const LEADER_HP: i32 = 20;
pub const INITIAL_HAND: usize = 4;
pub const HAND_LIMIT: usize = 9;
pub const BOARD_LIMIT: usize = 5;
/// リーダーエリアに置けるクレストと信仰の合計（docs/rules.md 9章）
pub const CREST_LIMIT: usize = 5;
pub const MAX_PP: i32 = 10;
pub const EP: i32 = 2;
pub const SEP: i32 = 2;
pub const EVOLVE_BONUS: i32 = 2;
pub const SUPER_EVOLVE_BONUS: i32 = 3;
pub const EVOLVE_TURN: [i32; 2] = [5, 4];
pub const SUPER_EVOLVE_TURN: [i32; 2] = [7, 6];
pub const EXTRA_PP_REFRESH_TURN: i32 = 6;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CardRef {
    pub iid: Iid,
    pub card: CardIdx,
}

/// 条件付きのドローの条件（相手に分かるのは条件だけ）。コストの条件は解決済みの値
#[derive(Clone, Copy, Debug)]
pub struct DrawHint {
    pub filter: &'static CardFilter,
    pub cost_eq: Option<i32>,
}

#[derive(Clone, Debug)]
pub struct HandCard {
    pub iid: Iid,
    pub card: CardIdx,
    pub cost_mod: i32,
    pub attack_mod: i32,
    pub defense_mod: i32,
    pub boosts: i32,
    pub x: Option<i32>,
    pub keywords: Kw,
    pub fused_kinds: Vec<CardIdx>,
    pub fused_this_turn: bool,
    pub revealed: bool,
    pub drawn_by: Option<DrawHint>,
    /// ローテーションで足した状態（既定値なら書き出さない）
    pub ext: HandExt,
}

/// 手札のカードの、ローテーションで足した状態
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HandExt {
    /// 手札にある間に進化・超進化した自分のフォロワーの数（＋「奥義ゲージを+1」）
    pub gauge_evolves: i32,
    /// 「コストをNにする」で決めた元にするコスト
    pub cost_set: Option<i32>,
    /// ターン終了まで
    pub temp_cost_mod: i32,
    pub temp_cost_set: Option<i32>,
    /// 【ラストワード】を失った（場に出たときに引き継ぐ）
    pub lost_last_words: bool,
}

impl HandExt {
    pub fn is_default(&self) -> bool {
        *self == HandExt::default()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Evolve {
    None,
    Evolved,
    SuperEvolved,
}

/// 場のカード（フォロワーとアミュレットを 1 つの形で持つ。使わない項目は既定値）
#[derive(Clone, Debug, PartialEq)]
pub struct OnBoard {
    pub iid: Iid,
    pub card: CardIdx,
    pub is_follower: bool,
    pub keywords: Kw,
    pub temp_keywords: Kw,
    pub granted: Vec<&'static Ability>,
    pub order: i32,
    // フォロワー
    pub attack: i32,
    pub defense: i32,
    pub max_defense: i32,
    pub temp_attack: i32,
    pub max_attacks: i32,
    pub attacks_this_turn: i32,
    pub entered_turn: i32,
    pub evolve: Evolve,
    pub cannot_attack_until: Option<i32>,
    pub x: Option<i32>,
    /// 能力の「自分のターンごとに1回」を使ったターン番号（能力の添字ごと）
    pub used_once: Vec<(u8, i32)>,
    // アミュレット
    pub countdown: Option<i32>,
    pub sigils: Option<i32>,
    /// 【証拠】アミュレットの証拠の数（第10弾）
    pub evidence: Option<i32>,
    pub acted_this_turn: bool,
    /// ローテーションで足した状態（既定値なら書き出さない）
    pub ext: BoardExt,
}

/// 場のカードの、ローテーションで足した状態
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BoardExt {
    /// 能力すべてを失った
    pub silenced: bool,
    /// フォロワーやリーダーを攻撃できない（付与。ターン終了までのものは temp）
    pub no_attack: bool,
    pub temp_no_attack: bool,
    /// 相手のターン終了まで持つキーワードと、その期限のターン
    pub timed_keywords: Kw,
    pub timed_until: i32,
    /// ターン終了まで持つ攻撃回数
    pub temp_max_attacks: i32,
    pub lost_last_words: bool,
    /// 結晶（アミュレットとして場にある）
    pub crystal: bool,
    /// 「順に1つ」の次の番号
    pub cycle: u8,
    /// 「働いていないランダム1つ」で働いた番号（ビット）
    pub used_options: u16,
    /// 手札で【融合】していた
    pub fused: bool,
    /// 【リアニメイト】で場に出て「死者」タイプが付いた（docs/rules.md 8章）
    pub undead: bool,
}

impl BoardExt {
    pub fn is_default(&self) -> bool {
        *self == BoardExt::default()
    }
}

impl OnBoard {
    #[inline]
    pub fn has_keyword(&self, k: Kw) -> bool {
        self.keywords.has(k) || self.temp_keywords.has(k) || self.ext.timed_keywords.has(k)
    }
    /// 潜伏を失う（攻撃したとき・自分の能力でダメージを与えたとき。docs/rules.md 8章）
    pub fn lose_ambush(&mut self) {
        self.keywords = self.keywords.without(AMBUSH);
        self.temp_keywords = self.temp_keywords.without(AMBUSH);
        self.ext.timed_keywords = self.ext.timed_keywords.without(AMBUSH);
    }
    #[inline]
    pub fn attack_value(&self) -> i32 {
        (self.attack + self.temp_attack).max(0)
    }
    /// カード固有の能力＋付与された能力（場で働くもの。能力を失っていれば付与されたものだけ。
    /// 結晶なら結晶の能力。【ラストワード】を失っていればそれを除く）
    pub fn abilities(&self) -> impl Iterator<Item = &'static Ability> + '_ {
        self.own_abilities()
            .iter()
            .chain(self.granted.iter().copied())
            .filter(move |a| {
                a.zone.is_none() && !(self.ext.lost_last_words && a.trigger.on() == On::LastWords)
            })
    }
    /// カード固有の能力（場の形による。能力を失っていれば空）
    pub fn own_abilities(&self) -> &'static [Ability] {
        if self.ext.silenced {
            return &[];
        }
        let ab = &data().abilities[self.card as usize];
        if self.ext.crystal {
            return ab
                .crystallize
                .as_ref()
                .map(|c| c.abilities.as_slice())
                .unwrap_or(&[]);
        }
        &ab.abilities
    }
    /// 常在の能力（能力を失っていれば無い）
    pub fn statics(&self) -> Option<&'static CardAbilities> {
        if self.ext.silenced {
            None
        } else {
            Some(&data().abilities[self.card as usize])
        }
    }
}

#[derive(Clone, Debug)]
pub struct CrestInstance {
    pub iid: Iid,
    pub crest: CrestIdx,
    pub countdown: Option<i32>,
    pub order: i32,
    pub used_once: Vec<(u8, i32)>,
    /// 「順に1つ」の次の番号・「働いていないランダム1つ」で働いた番号（ビット）
    pub cycle: u8,
    pub used_options: u16,
}

/// 信仰（デッキに信仰を持つカードがあればマリガンの後に付く）
#[derive(Clone, Debug, PartialEq)]
pub struct FaithState {
    pub iid: Iid,
    /// 信仰を持つカード（能力の定義はそのカードの faith）
    pub card: CardIdx,
    pub value: i32,
    /// 「自分の信仰は「…」を持つ」で得た能力
    pub granted: Vec<&'static Ability>,
}

/// プレイヤーの、ローテーションで足した状態（既定値なら書き出さない）
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlayerExt {
    /// デッキにローテーションのカード（スターターのカード以外）がある。このバトル中の記録はこのときだけ取る
    /// （スターターの対戦の局面を変えないため）
    pub rotation: bool,
    /// このバトル中に場に出た自分のフォロワーのカード（カードの順に並べる。出た順は問わない）。連携はこの数
    pub entered: Shared<CardIdx>,
    /// このバトル中に自分のフォロワーが進化した回数（効果による進化・超進化を含む）
    pub evolved_count: i32,
    /// このバトル中に自分がプレイしたカードの元のコスト（ビット。31以上は31）
    pub played_costs: u32,
    /// 自分のフォロワーがリーダーを攻撃した最後の自分のターン数と、その前にリーダーを攻撃したターン数（0 は無し）
    pub attacked_leader_turn: i32,
    pub attacked_leader_prev: i32,
    pub faith: Option<FaithState>,
    /// リーダーの受けるダメージの上限 (atLeast, to, 期限のターン。0 は無期限)
    pub leader_cap: Option<(i32, i32, i32)>,
    /// リーダーの受けるダメージの加算
    pub leader_plus: i32,
    /// 自分がアミュレット・証拠・アミュレットを最後に【アクト】したターン数（0 は無し。「このターン中に…アクトしていたなら」）
    pub acted_amulet_turn: i32,
    pub acted_evidence_turn: i32,
    /// このバトル中に自分が手札からプレイしたカード（カードの順。相手にも見える）。ルールには影響しない。
    /// 相手の AI が、こちらのデッキを推定するのに使う（OppDeckPrior、2026-12-11）
    pub played: Shared<CardIdx>,
    /// このターンにエクストラPPを使い、増えた1点をまだ使い切っていない（このままターンを終えると使用が取り消される。docs/rules.md 4章）
    pub extra_pp_unspent: bool,
    /// 今の解決の中で自分の場から消滅したカードの、離れる直前の状態（「それを消滅して、コピーを出す」用。解決が終わると空にする）
    pub banished: Vec<OnBoard>,
}

impl PlayerExt {
    pub fn is_default(&self) -> bool {
        *self == PlayerExt::default()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct DestroyedRecord {
    pub card: CardIdx,
    pub attack: i32,
    pub defense: i32,
}

#[derive(Clone, Debug)]
pub struct PlayerState {
    pub leader_hp: i32,
    pub leader_max_hp: i32,
    pub max_pp: i32,
    pub pp: i32,
    pub ep: i32,
    pub sep: i32,
    pub extra_pp_available: bool,
    pub turn_count: i32,
    pub deck: Shared<CardRef>,
    /// 手札から山札に戻ったカードの、手札で付いた状態（スペルブーストの回数・コスト変化等）。
    /// 山札のカードと iid で対応し、引いたときにこの状態のまま手札に戻る。状態の変わっていないカードは持たない
    pub deck_kept: Vec<HandCard>,
    pub hand: Shared<HandCard>,
    pub board: Shared<OnBoard>,
    pub crests: Shared<CrestInstance>,
    pub graveyard: i32,
    pub graveyard_followers: Shared<CardIdx>,
    pub destroyed_amulets: Shared<CardIdx>,
    /// 手札から捨てたカードのうち、相手にはどのカードか分からないもの。ルールには影響しない。
    /// 相手の AI の determinization で、伏せた手札・山札と合わせて並べ直す
    pub hidden_discards: Shared<CardIdx>,
    pub destroyed_this_turn: Shared<DestroyedRecord>,
    pub combo: i32,
    pub evolved_this_turn: bool,
    pub ep_evolved_this_turn: Option<CardIdx>,
    pub sep_evolved_this_turn: Option<CardIdx>,
    pub mulligan_done: bool,
    pub ext: PlayerExt,
    /// このプレイヤーの伏せたカード（手札・山札）に公開された変更の記録（PublicMod）。ルールには影響しない。
    /// 相手の AI の determinize が、引き直したカードに当て直す
    pub public_mods: Shared<PublicMod>,
}

/// 伏せたカード（手札・山札）全体に公開された変更。相手に分かるのは「そのときゾーンにあったカードのうち、
/// 条件に合うものが変わった」ことだけで、どのカードに当たったかは見えない（ユーザー確認 2026-12-11）
#[derive(Clone, Debug)]
pub struct PublicMod {
    /// そのとき持ち主の手札（または山札）にあったカード（昇順）
    pub iids: Rc<[Iid]>,
    /// 当たる条件（None は全カード）。値で決まるコストの条件は記録したときに解決した値（DrawHint と同じ）
    pub cond: Option<DrawHint>,
    /// 奥義ゲージを使うカードだけに当たる（進化したときの奥義ゲージ）
    pub uses_gauge: bool,
    pub op: PublicOp,
    /// 記録したターン（GameState::turn。ターン終了までの変更はこのターンだけ当てる）
    pub turn: i32,
}

/// PublicMod の変更（効果の処理と同じ変え方で手札のカードに当てる）
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PublicOp {
    Buff { attack: i32, defense: i32 },
    Cost { amount: i32, temp: bool },
    SetCost { value: i32, temp: bool },
    Boost(i32),
    Gauge(i32),
    Keyword(Kw),
    LoseLastWords,
}

impl PublicOp {
    /// h（手札のカード、または山札のカードの状態）に当てる。temp はターン終了までの変更
    pub fn apply(self, h: &mut HandCard) {
        match self {
            PublicOp::Buff { attack, defense } => {
                h.attack_mod += attack;
                h.defense_mod += defense;
            }
            PublicOp::Cost { amount, temp } => {
                if temp {
                    h.ext.temp_cost_mod += amount;
                } else {
                    h.cost_mod += amount;
                }
            }
            PublicOp::SetCost { value, temp } => {
                if temp {
                    h.ext.temp_cost_set = Some(value);
                } else {
                    h.ext.cost_set = Some(value);
                    h.cost_mod = 0;
                    h.ext.temp_cost_mod = 0;
                    h.ext.temp_cost_set = None;
                }
            }
            PublicOp::Boost(n) => h.boosts += n,
            PublicOp::Gauge(n) => h.ext.gauge_evolves += n,
            PublicOp::Keyword(k) => h.keywords = h.keywords.with(k),
            PublicOp::LoseLastWords => h.ext.lost_last_words = true,
        }
    }
    /// ターン終了までの変更
    pub fn is_temp(self) -> bool {
        matches!(
            self,
            PublicOp::Cost { temp: true, .. } | PublicOp::SetCost { temp: true, .. }
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    Mulligan,
    Main,
    Ended,
}

/// 能力の解決中の文脈
#[derive(Clone, Debug, Default)]
pub struct Ctx {
    pub controller: PlayerIndex,
    pub source: Iid,
    pub event: Option<Iid>,
    pub slots: Vec<(SlotId, Vec<Iid>)>,
    pub vars: Vec<(VarId, i32)>,
    pub enhanced: bool,
    pub source_x: Option<i32>,
    pub source_attack: i32,
    /// ローテーションで足した文脈（既定値なら書き出さない）
    pub ext: CtxExt,
}

/// 能力の解決中の文脈の、ローテーションで足したもの
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CtxExt {
    /// プレイで払ったPP
    pub paid_cost: i32,
    /// プレイしたときの奥義ゲージ
    pub gauge: Option<i32>,
    /// これのカード（場・手札を離れていても分かるように）
    pub source_card: Option<CardIdx>,
    /// これのコスト（プレイ・捨てたとき）
    pub source_cost: Option<i32>,
    /// これに【融合】していた
    pub fused: bool,
    /// 能力を誘発させたカード（場・手札を離れていても分かるように）
    pub event_card: Option<CardIdx>,
    /// 能力を誘発させたカードの元のコスト（アクセラレート・結晶でプレイして、本体と違うときだけ）
    pub event_cost: Option<i32>,
    /// スロットに入れたカード（iid, カード, 持ち主）。場・手札を離れても選んだカードが分かるように
    pub slot_cards: Vec<(Iid, CardIdx, PlayerIndex)>,
    /// 能力の元が無くなったときの「順に1つ」「働いていないもの」の状態（カウントダウンで失ったクレスト・アミュレット）
    pub source_options: Option<(u8, u16)>,
    /// 能力の元が無くなっていても働く（同じタイミングのカウントダウンで失ったカードの「自分のターン開始時」の能力。docs/rules.md 11章）
    pub detached: bool,
}

impl Ctx {
    pub fn new(controller: PlayerIndex, source: Iid) -> Ctx {
        Ctx {
            controller,
            source,
            ..Ctx::default()
        }
    }
    pub fn slot(&self, s: SlotId) -> &[Iid] {
        self.slots
            .iter()
            .find(|(k, _)| *k == s)
            .map(|(_, v)| v.as_slice())
            .unwrap_or(&[])
    }
    pub fn set_slot(&mut self, s: SlotId, v: Vec<Iid>) {
        match self.slots.iter_mut().find(|(k, _)| *k == s) {
            Some(e) => e.1 = v,
            None => self.slots.push((s, v)),
        }
    }
    pub fn var(&self, v: VarId) -> i32 {
        self.vars
            .iter()
            .find(|(k, _)| *k == v)
            .map(|(_, x)| *x)
            .unwrap_or(0)
    }
    pub fn set_var(&mut self, v: VarId, x: i32) {
        match self.vars.iter_mut().find(|(k, _)| *k == v) {
            Some(e) => e.1 = x,
            None => self.vars.push((v, x)),
        }
    }
}

/// 解決スタックの効果（能力の DSL か、エンジン内部の処理）
#[derive(Clone, Copy, Debug)]
pub enum FEff {
    Dsl(&'static Effect),
    /// 【攻撃時】【交戦時】の能力の後（攻撃先を破壊していれば、誘発した能力より先にぶっとばし）
    AttackAbilitiesEnd,
    Combat {
        attacker: Iid,
        target: Option<Iid>,
    },
    CombatEnd,
    EndTurn,
    Cleanup,
    StartTurn,
    StartTurnDraw,
    FinishMulligan,
}

/// フレームの効果の並び。能力の効果はデータをそのまま指す（解決のたびに並びを作らない）
#[derive(Clone, Debug)]
pub enum Effects {
    /// 能力の効果（FEff::Dsl の並びと同じ）
    Dsl(&'static [Effect]),
    /// エンジン内部の処理 1〜2 個（先頭の n 個）
    Internal([FEff; 2], u8),
    List(Vec<FEff>),
}

impl Effects {
    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Effects::Dsl(e) => e.len(),
            Effects::Internal(_, n) => *n as usize,
            Effects::List(v) => v.len(),
        }
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// i 番目の効果（範囲外なら panic）
    #[inline]
    pub fn get(&self, i: usize) -> FEff {
        match self {
            Effects::Dsl(e) => FEff::Dsl(&e[i]),
            Effects::Internal(a, n) => a[..*n as usize][i],
            Effects::List(v) => v[i],
        }
    }
    pub fn iter(&self) -> impl Iterator<Item = FEff> + '_ {
        (0..self.len()).map(|i| self.get(i))
    }
    /// エンジン内部の処理の並び
    pub fn internal(list: &[FEff]) -> Effects {
        match *list {
            [a] => Effects::Internal([a, FEff::CombatEnd], 1),
            [a, b] => Effects::Internal([a, b], 2),
            _ => Effects::List(list.to_vec()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Frame {
    pub effects: Effects,
    pub pc: usize,
    pub ctx: Ctx,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Pending {
    Choose {
        player: PlayerIndex,
        slot: SlotId,
        candidates: Vec<Iid>,
        count: usize,
    },
    Mode {
        player: PlayerIndex,
        options: usize,
    },
}

impl Pending {
    pub fn player(&self) -> PlayerIndex {
        match self {
            Pending::Choose { player, .. } | Pending::Mode { player, .. } => *player,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Queued {
    pub ability: &'static Ability,
    pub ctx: Ctx,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AttackInProgress {
    pub attacker: Iid,
    pub defender: Iid,
    pub super_evolved: bool,
    pub defender_destroyed: bool,
}

#[derive(Clone, Debug)]
pub struct GameState {
    pub phase: Phase,
    pub players: [PlayerState; 2],
    pub first: PlayerIndex,
    pub active: PlayerIndex,
    pub turn: i32,
    pub winner: Option<PlayerIndex>,
    pub rng: u32,
    pub next_iid: Iid,
    pub next_order: i32,
    pub stack: Vec<Frame>,
    pub queue: VecDeque<Queued>,
    pub pending: Option<Pending>,
    pub attack: Option<AttackInProgress>,
}

/// 攻撃先（None はリーダー）
pub type AttackTarget = Option<Iid>;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Action {
    Mulligan { player: PlayerIndex, swap: Vec<Iid> },
    Play(Iid),
    Attack { attacker: Iid, target: AttackTarget },
    Evolve(Iid),
    SuperEvolve(Iid),
    Act(Iid),
    Fuse { host: Iid, materials: Vec<Iid> },
    ExtraPp,
    Choose(Vec<Iid>),
    Mode(usize),
    EndTurn,
}

// ---- 乱数（mulberry32） ----

/// 乱数を 1 つ生成し、[0, 1) の値と次の状態を返す
#[inline]
pub fn next_random(state: u32) -> (f64, u32) {
    let next = state.wrapping_add(0x6d2b79f5);
    let mut t = next;
    t = (t ^ (t >> 15)).wrapping_mul(t | 1);
    t ^= t.wrapping_add((t ^ (t >> 7)).wrapping_mul(t | 61));
    (((t ^ (t >> 14)) as f64) / 4294967296.0, next)
}

impl GameState {
    /// [0, n) の整数
    #[inline]
    pub fn rng_int(&mut self, n: usize) -> usize {
        let (v, next) = next_random(self.rng);
        self.rng = next;
        (v * n as f64).floor() as usize
    }
    pub fn shuffle<T>(&mut self, arr: &mut [T]) {
        let mut i = arr.len();
        while i > 1 {
            i -= 1;
            let j = self.rng_int(i + 1);
            arr.swap(i, j);
        }
    }
}

/// 山札から条件付きで引くときの条件
pub type DeckFilter<'a> = &'a dyn Fn(&GameState, &CardRef) -> bool;

// ---- 基本操作 ----

#[inline]
pub fn opponent(p: PlayerIndex) -> PlayerIndex {
    1 - p
}
#[inline]
pub fn leader_id(p: PlayerIndex) -> Iid {
    -(p as Iid + 1)
}
#[inline]
pub fn is_leader(id: Iid) -> bool {
    id < 0
}
#[inline]
pub fn leader_owner(id: Iid) -> PlayerIndex {
    if id == -1 {
        0
    } else {
        1
    }
}

#[inline]
pub fn card(idx: CardIdx) -> &'static Card {
    &data().cards[idx as usize]
}
#[inline]
pub fn abilities_of(idx: CardIdx) -> &'static CardAbilities {
    &data().abilities[idx as usize]
}
pub fn crest_abilities_of(idx: CrestIdx) -> &'static [Ability] {
    data().crest_abilities[idx as usize]
        .as_ref()
        .map(|a| a.abilities.as_slice())
        .unwrap_or(&[])
}

/// 手札のカードに、作り直したときと違う状態（公開・条件付きドローの印を除く）が付いているか
pub fn hand_state_changed(h: &HandCard) -> bool {
    h.cost_mod != 0
        || h.attack_mod != 0
        || h.defense_mod != 0
        || h.boosts != 0
        || h.x != abilities_of(h.card).initial_x
        || h.keywords != Kw::EMPTY
        || !h.fused_kinds.is_empty()
        || h.fused_this_turn
        || !h.ext.is_default()
}

/// カードの元のコスト。結晶として場に出た（プレイした）ものは、結晶のコスト（docs/rules.md 12章）
pub fn original_cost(c: CardIdx, crystal: bool) -> i32 {
    match &abilities_of(c).crystallize {
        Some(a) if crystal => a.cost,
        _ => card(c).cost,
    }
}

/// 手札でのコスト h をプレイするのに要るPPの下限（エンハンスはコスト増加の影響を受けない。docs/rules.md 11章）
pub fn least_play_cost(c: CardIdx, cost: i32) -> i32 {
    card(c).enhance.map_or(cost, |e| cost.min(e))
}

pub fn hand_cost(h: &HandCard) -> i32 {
    if let Some(v) = h.ext.temp_cost_set {
        return v.max(0);
    }
    (h.ext.cost_set.unwrap_or(card(h.card).cost) + h.cost_mod + h.ext.temp_cost_mod).max(0)
}

impl GameState {
    pub fn turn_order(&self) -> [PlayerIndex; 2] {
        [self.active, opponent(self.active)]
    }

    pub fn lose(&mut self, loser: PlayerIndex) {
        if self.phase == Phase::Ended {
            return;
        }
        self.phase = Phase::Ended;
        self.winner = Some(opponent(loser));
        self.stack.clear();
        self.queue.clear();
        self.pending = None;
    }

    /// 両リーダーの体力を確認し、0以下なら決着させる。同時なら手番のプレイヤーの敗北
    pub fn check_leaders(&mut self) {
        let d0 = self.players[0].leader_hp <= 0;
        let d1 = self.players[1].leader_hp <= 0;
        if d0 && d1 {
            self.lose(self.active);
        } else if d0 {
            self.lose(0);
        } else if d1 {
            self.lose(1);
        }
    }

    /// 場のカード (プレイヤー, 添字)
    #[inline]
    pub fn find_board(&self, iid: Iid) -> Option<(PlayerIndex, usize)> {
        for (p, pl) in self.players.iter().enumerate() {
            if let Some(i) = pl.board.iter().position(|c| c.iid == iid) {
                return Some((p, i));
            }
        }
        None
    }

    #[inline]
    pub fn find_follower(&self, iid: Iid) -> Option<(PlayerIndex, usize)> {
        self.find_board(iid)
            .filter(|&(p, i)| self.players[p].board[i].is_follower)
    }

    #[inline]
    pub fn board_card(&self, iid: Iid) -> Option<&OnBoard> {
        self.find_board(iid).map(|(p, i)| &self.players[p].board[i])
    }

    #[inline]
    pub fn board_card_mut(&mut self, iid: Iid) -> Option<&mut OnBoard> {
        self.find_board(iid)
            .map(move |(p, i)| &mut self.players[p].board.make_mut()[i])
    }

    #[inline]
    pub fn follower(&self, iid: Iid) -> Option<&OnBoard> {
        self.board_card(iid).filter(|c| c.is_follower)
    }

    #[inline]
    pub fn find_hand(&self, iid: Iid) -> Option<(PlayerIndex, usize)> {
        for (p, pl) in self.players.iter().enumerate() {
            if let Some(i) = pl.hand.iter().position(|c| c.iid == iid) {
                return Some((p, i));
            }
        }
        None
    }

    #[inline]
    pub fn hand_card(&self, iid: Iid) -> Option<&HandCard> {
        self.find_hand(iid).map(|(p, i)| &self.players[p].hand[i])
    }

    pub fn evolve_turn_reached(&self, p: PlayerIndex) -> bool {
        let order = if p == self.first { 0 } else { 1 };
        self.players[p].turn_count >= EVOLVE_TURN[order]
    }

    pub fn super_evolve_turn_reached(&self, p: PlayerIndex) -> bool {
        let order = if p == self.first { 0 } else { 1 };
        self.players[p].turn_count >= SUPER_EVOLVE_TURN[order]
    }

    pub fn new_iid(&mut self) -> Iid {
        let i = self.next_iid;
        self.next_iid += 1;
        i
    }

    pub fn new_hand_card(&mut self, c: CardIdx, iid: Option<Iid>) -> HandCard {
        let iid = match iid {
            Some(i) => i,
            None => self.new_iid(),
        };
        HandCard {
            iid,
            card: c,
            cost_mod: 0,
            attack_mod: 0,
            defense_mod: 0,
            boosts: 0,
            x: abilities_of(c).initial_x,
            keywords: Kw::EMPTY,
            fused_kinds: Vec::new(),
            fused_this_turn: false,
            revealed: false,
            drawn_by: None,
            ext: HandExt::default(),
        }
    }

    /// 手札のカードを p の山札の末尾に戻す（並べ替えは呼ぶ側）。手札で付いた状態は維持する（公開・条件付きドローの印は情報なので消す）
    pub fn return_to_deck(&mut self, p: PlayerIndex, mut h: HandCard) {
        self.players[p].deck.make_mut().push(CardRef {
            iid: h.iid,
            card: h.card,
        });
        h.revealed = false;
        h.drawn_by = None;
        if hand_state_changed(&h) {
            self.players[p].deck_kept.push(h);
        }
    }

    /// p の伏せたゾーンのカード iids 全体への公開された変更を記録する（PublicMod）
    pub fn log_public(
        &mut self,
        p: PlayerIndex,
        mut iids: Vec<Iid>,
        cond: Option<DrawHint>,
        uses_gauge: bool,
        op: PublicOp,
    ) {
        if iids.is_empty() {
            return;
        }
        iids.sort_unstable();
        let turn = self.turn;
        self.players[p].public_mods.make_mut().push(PublicMod {
            iids: iids.into(),
            cond,
            uses_gauge,
            op,
            turn,
        });
    }

    /// p の山札のカード iid の、手札で付いた状態を取り出す（山札から離れるときに呼ぶ）
    pub fn take_kept(&mut self, p: PlayerIndex, iid: Iid) -> Option<HandCard> {
        let kept = &mut self.players[p].deck_kept;
        let i = kept.iter().position(|h| h.iid == iid)?;
        Some(kept.remove(i))
    }

    /// p の山札のカード r のコスト（手札から戻って手札での状態を持つなら、変化したコスト）
    pub fn deck_cost(&self, p: PlayerIndex, r: &CardRef) -> i32 {
        match self.players[p].deck_kept.iter().find(|h| h.iid == r.iid) {
            Some(h) => hand_cost(h),
            None => card(r.card).cost,
        }
    }

    /// 場に出すカードの実体を作る（手札からなら手札での変化を引き継ぐ）
    pub fn new_board_card(&mut self, c: CardIdx, from: Option<&HandCard>) -> OnBoard {
        let cd = card(c);
        let iid = match from {
            Some(h) => h.iid,
            None => self.new_iid(),
        };
        let order = self.next_order;
        self.next_order += 1;
        let keywords = cd
            .keywords
            .with(from.map(|h| h.keywords).unwrap_or_default());
        let mut b = OnBoard {
            iid,
            card: c,
            is_follower: cd.ctype == CardType::Follower,
            keywords,
            temp_keywords: Kw::EMPTY,
            granted: Vec::new(),
            order,
            attack: 0,
            defense: 0,
            max_defense: 0,
            temp_attack: 0,
            max_attacks: 0,
            attacks_this_turn: 0,
            entered_turn: 0,
            evolve: Evolve::None,
            cannot_attack_until: None,
            x: None,
            used_once: Vec::new(),
            countdown: None,
            sigils: None,
            evidence: None,
            acted_this_turn: false,
            ext: BoardExt::default(),
        };
        // 手札で【融合】していた（ローテーションのカードの「これに融合していたなら」用。スターターの局面は変えない）
        if data().uses_fused[c as usize] && from.is_some_and(|h| !h.fused_kinds.is_empty()) {
            b.ext.fused = true;
        }
        if from.is_some_and(|h| h.ext.lost_last_words) {
            b.ext.lost_last_words = true;
        }
        if b.is_follower {
            let defense = (cd.defense + from.map(|h| h.defense_mod).unwrap_or(0)).max(0);
            b.attack = (cd.attack + from.map(|h| h.attack_mod).unwrap_or(0)).max(0);
            b.defense = defense;
            b.max_defense = defense;
            b.max_attacks = cd.max_attacks;
            b.entered_turn = self.turn;
            b.x = from.and_then(|h| h.x).or(abilities_of(c).initial_x);
        } else {
            b.countdown = if cd.ctype == CardType::Amulet {
                cd.countdown
            } else {
                None
            };
            b.sigils = if cd.earth_sigil { Some(1) } else { None };
            b.evidence = if cd.evidence { Some(1) } else { None };
        }
        b
    }

    /// 結晶（カウントダウンアミュレット）として場に出すカードの実体を作る（docs/rules.md 12章）
    pub fn new_crystal(&mut self, c: CardIdx, from: Option<&HandCard>) -> OnBoard {
        let mut b = self.new_board_card(c, from);
        b.is_follower = false;
        b.ext.crystal = true;
        b.keywords = Kw::EMPTY;
        b.countdown = abilities_of(c)
            .crystallize
            .as_ref()
            .and_then(|a| a.countdown);
        b.attack = 0;
        b.defense = 0;
        b.max_defense = 0;
        b.max_attacks = 0;
        b
    }

    /// 手札に加える。上限なら墓場へ。加えたら true
    pub fn add_hand_card(&mut self, p: PlayerIndex, c: HandCard) -> bool {
        let pl = &mut self.players[p];
        if pl.hand.len() >= HAND_LIMIT {
            pl.graveyard += 1;
            return false;
        }
        pl.hand.make_mut().push(c);
        true
    }

    /// 山札から引く。filter 付きは該当カードが無ければ何もしない。山札切れで敗北。引いた手札の iid を返す
    pub fn draw_cards(
        &mut self,
        p: PlayerIndex,
        n: i32,
        filter: Option<DeckFilter>,
        hint: Option<DrawHint>,
    ) -> Vec<Iid> {
        let mut drawn = Vec::new();
        let mut i = 0;
        while i < n && self.phase != Phase::Ended {
            i += 1;
            let r = match filter {
                Some(f) => {
                    let idx = self.players[p].deck.iter().position(|r| f(self, r));
                    match idx {
                        Some(idx) => self.players[p].deck.make_mut().remove(idx),
                        None => break,
                    }
                }
                None => {
                    if self.players[p].deck.is_empty() {
                        self.lose(p);
                        break;
                    }
                    self.players[p].deck.make_mut().remove(0)
                }
            };
            let mut c = match self.take_kept(p, r.iid) {
                Some(k) => k,
                None => self.new_hand_card(r.card, Some(r.iid)),
            };
            if hint.is_some() {
                c.drawn_by = hint;
            }
            if self.add_hand_card(p, c) {
                drawn.push(r.iid);
            }
        }
        drawn
    }

    pub fn can_add_to_board(&self, p: PlayerIndex) -> bool {
        self.players[p].board.len() < BOARD_LIMIT
    }

    /// クレストを持てるか（同名を持っていれば持てず、カウントダウンも変わらない。docs/rules.md 9章）
    pub fn can_add_crest(&self, p: PlayerIndex, crest: CrestIdx) -> bool {
        let pl = &self.players[p];
        pl.crests.len() + (pl.ext.faith.is_some() as usize) < CREST_LIMIT
            && pl.crests.iter().all(|c| c.crest != crest)
    }

    /// p のPPを払う
    pub fn spend_pp(&mut self, p: PlayerIndex, amount: i32) {
        let pl = &mut self.players[p];
        pl.pp -= amount;
        // エクストラPPが無ければ払えなかったところまで使ったら、使用した扱いになる（docs/rules.md 4章）
        if pl.pp <= 0 {
            pl.ext.extra_pp_unspent = false;
        }
    }
}

/// orders が昇順でなければ、昇順に並べた添字（安定）
pub fn order_perm(orders: impl Iterator<Item = i32> + Clone) -> Option<Vec<usize>> {
    let mut prev = i32::MIN;
    let mut sorted = true;
    for o in orders.clone() {
        if o < prev {
            sorted = false;
            break;
        }
        prev = o;
    }
    if sorted {
        return None;
    }
    let v: Vec<i32> = orders.collect();
    let mut idx: Vec<usize> = (0..v.len()).collect();
    idx.sort_by_key(|&i| v[i]);
    Some(idx)
}
