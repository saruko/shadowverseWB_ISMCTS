"""SWB-RL の学習済みモデル（PPO）と、このリポジトリの探索 AI（`svwb serve`）を対戦させる物差し。

審判は SWB-RL の Python エンジン（https://github.com/jacklee12312/SWB-RL 、MIT）。相手の席は SWB-RL のモデルが
自分のエンジンの観測で打つ。こちらの席は、同じ試合を自分のエンジンで並走させ（状態トラッカー）、その局面で
`svwb serve` の think が選んだ 1 手を SWB-RL の操作に直して打つ。毎手、両方のエンジンの見えている情報
（手札の中身・場・リーダーの体力・PP）を比べ、引いたカードの中身は SWB-RL に合わせ、食い違いは数える。
場が食い違ったら（ルールの違い・乱数の結果の違い）、その試合は「同期外れ」として勝敗に数えない。

使い方（SWB-RL は別の場所に clone し、リリースの active を展開しておく）:
  python -I scripts/swbrl_arena.py --swbrl C:/Users/goodt/dev/swb-rl --svwb rust/target/release/svwb.exe \
      --games 20 [--model seed_20260903] [--opts '{}'] [--start 0] [--out arena.jsonl]

デッキは SWB-RL の国際大会のデッキ（data/decks/international_qr_*）。g 番目の試合は、デッキの組と席を
g から決める（席と先後は試合番号の偶奇で入れ替わる）。チェックポイントは pickle の中身を
許可した型だけで読む（torch.load の weights_only=True）。
"""

from __future__ import annotations

import argparse
import codecs
import collections
import json
import subprocess
import sys
import time
from pathlib import Path


def load_swbrl(root: Path, model: str):
    """SWB-RL を読み込み、モデル（学習器）を返す。チェックポイントは許可した型だけで読む"""
    sys.path.insert(0, str(root))
    import numpy as np
    import torch
    import swb.rl.checkpoint as ck
    from swb.db.repository import CardRepository
    from swb.engine.environment import EnvironmentSnapshot
    from swb.engine.resolution import GameConfig, GameEngineSnapshot
    from swb.rl.runtime import WorkerAssetsSnapshot

    torch.set_num_threads(1)
    # チェックポイントの pickle が参照する型（scratch の静的走査で確かめたもの。os・eval などは無い）
    safe = [EnvironmentSnapshot, GameConfig, GameEngineSnapshot, codecs.encode, collections.OrderedDict,
            np._core.multiarray._reconstruct, np.dtype, np.ndarray, torch.torch_version.TorchVersion]
    safe += [getattr(np.dtypes, n) for n in dir(np.dtypes) if n.endswith("DType")]

    def safe_payload(path):
        with torch.serialization.safe_globals(safe):
            payload = torch.load(path, map_location="cpu", weights_only=True)
        if payload.get("checkpoint_schema_version") != ck.CHECKPOINT_SCHEMA_VERSION:
            raise ValueError(f"チェックポイントの版が違います: {path}")
        return payload

    ck._load_payload = safe_payload
    snapshot = WorkerAssetsSnapshot.build(CardRepository(root / "data/cards.sqlite3"))
    path = root / "data/checkpoints/ppo_evolving_league/generation_001" / model / "final.pt"
    # 学習を続けるための設定（作者の PC の対戦相手の一覧など）は使わないので、学習器だけを作れる値で上書きする
    trainer = ck.load_checkpoint(
        path, snapshot, restore_rng_state=False, replace_opponent_pool=True,
        config_overrides={"opponent_external_manifest": None, "opponent_external_weight": 0.0,
                          "opponent_current_weight": 1.0, "opponent_historical_weight": 0.0, "rollout_workers": 1})
    trainer.model.eval()
    return trainer


class Serve:
    """`svwb serve` の子プロセス（JSON Lines）"""

    def __init__(self, exe: str, opts: str, seed: int) -> None:
        self.p = subprocess.Popen([exe, "serve", "--opts", opts, "--seed", str(seed)], stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, text=True, encoding="utf-8", bufsize=1)

    def __call__(self, **req):
        assert self.p.stdin and self.p.stdout
        self.p.stdin.write(json.dumps(req, ensure_ascii=False) + "\n")
        r = json.loads(self.p.stdout.readline())
        if not r.get("ok"):
            raise RuntimeError(f"svwb serve: {r.get('error')}（{req['cmd']}）")
        return r

    def close(self) -> None:
        if self.p.stdin:
            self.p.stdin.close()
        self.p.wait(timeout=30)


class Desync(Exception):
    """両方のエンジンの局面が揃わなくなった（その試合は勝敗に数えない）"""


def their_hand(env, p):
    return [str(h.definition.card_id) for h in env.players[p].hand]


def their_board(env, p):
    out = []
    for e in env.players[p].board:
        unit = hasattr(e, "attack")
        out.append((str(e.definition.card_id), e.attack if unit else None, e.health if unit else None))
    return out


def our_board(s, p):
    return [(c["cardId"], c.get("attack") if c["kind"] == "follower" else None,
             c.get("defense") if c["kind"] == "follower" else None) for c in s["players"][p]["board"]]


def sync_hand(s, p, target, stats, strict=True):
    """自分のエンジンの手札を、SWB-RL の手札と同じ中身・並びにする（引いたカードの違いを直す）。
    まず手札の中で並べ替え、足りなければ山札のカードと中身を入れ替える。strict でなければ枚数の違いは後で直す"""
    hand = s["players"][p]["hand"]
    if len(hand) != len(target):
        if strict:
            raise Desync(f"手札の枚数 P{p}: 自分 {len(hand)} / SWB-RL {len(target)}")
        return
    deck = s["players"][p]["deck"]
    for i, want in enumerate(target):
        if hand[i]["cardId"] == want:
            continue
        j = next((j for j in range(i + 1, len(hand)) if hand[j]["cardId"] == want and target[j] != want), None)
        if j is not None:
            hand[i], hand[j] = hand[j], hand[i]
            continue
        d = next((d for d in deck if d["cardId"] == want and "kept" not in d), None)
        if d is None:
            raise Desync(f"P{p} の山札に {want} が無い")
        d["cardId"], hand[i]["cardId"] = hand[i]["cardId"], want
        stats["drawFix"] += 1


def compare(s, env, stats):
    """見えている情報を比べる。場が違えば同期外れ、数値の違いは数える"""
    for p in (0, 1):
        tb, ob = their_board(env, p), our_board(s, p)
        if [c for c, _, _ in tb] != [c for c, _, _ in ob]:
            raise Desync(f"P{p} の場: SWB-RL {[c for c, _, _ in tb]} / 自分 {[c for c, _, _ in ob]}")
        if tb != ob:
            stats["statDiff"] += 1
        if env.players[p].health != s["players"][p]["leaderHp"]:
            stats["hpDiff"] += 1
        if env.players[p].mana != s["players"][p]["pp"]:
            stats["ppDiff"] += 1


def board_pos(s, iid):
    for p in (0, 1):
        for i, c in enumerate(s["players"][p]["board"]):
            if c["iid"] == iid:
                return p, "board", i
        for i, c in enumerate(s["players"][p]["hand"]):
            if c["iid"] == iid:
                return p, "hand", i
    if iid < 0:
        return -iid - 1, "leader", 0
    raise Desync(f"自分の局面に iid {iid} が無い")


def their_entity(env, pos):
    p, zone, i = pos
    if zone == "leader":
        return ("leader", p)
    lst = env.players[p].board if zone == "board" else env.players[p].hand
    if i >= len(lst):
        raise Desync(f"SWB-RL の {zone} P{p} に {i} 番目が無い")
    return ("entity", lst[i].entity_id)


def our_iid(s, env, opt):
    """SWB-RL の選択肢（entity か leader）を、同じ位置の自分の局面の iid に直す"""
    if opt.leader_player_index is not None and opt.entity_id is None:
        return -(opt.leader_player_index + 1)
    for p in (0, 1):
        for zone, lst in (("board", env.players[p].board), ("hand", env.players[p].hand)):
            for i, e in enumerate(lst):
                if e.entity_id == opt.entity_id:
                    ours = s["players"][p]["board" if zone == "board" else "hand"]
                    if i >= len(ours):
                        raise Desync("選択肢の位置が自分の局面に無い")
                    return ours[i]["iid"]
    raise Desync(f"選択肢 {opt.label} の対象が分からない")


def to_commands(env, s, me, a):
    """自分のエンジンの 1 手を SWB-RL の操作の候補（PlayCard はモードの違いで複数）に直す"""
    from swb.engine.commands import (ActivateAmulet, Attack, BeginFusion, EndTurn, Evolve, PlayCard, SuperEvolve,
                                     UseExtraPP)
    legal = env._cached_legal_commands()
    t = a["type"]
    if t == "endTurn":
        return [EndTurn(me)]
    if t == "extraPp":
        return [UseExtraPP(me)]
    if t == "play":
        _, _, i = board_pos(s, a["iid"])
        return [c for c in legal if isinstance(c, PlayCard) and c.hand_index == i]
    if t in ("evolve", "superEvolve", "act"):
        _, _, i = board_pos(s, a["iid"])
        eid = env.players[me].board[i].entity_id
        cls = {"evolve": Evolve, "superEvolve": SuperEvolve, "act": ActivateAmulet}[t]
        return [c for c in legal if isinstance(c, cls) and getattr(c, "unit_id", getattr(c, "amulet_id", None)) == eid]
    if t == "attack":
        _, _, i = board_pos(s, a["attacker"])
        att = env.players[me].board[i].entity_id
        tgt = None if a["target"] == "leader" else their_entity(env, board_pos(s, a["target"]))[1]
        return [c for c in legal if isinstance(c, Attack) and c.attacker_id == att and c.target_id == tgt]
    if t == "fuse":
        _, _, i = board_pos(s, a["host"])
        eid = env.players[me].hand[i].entity_id
        return [c for c in legal if isinstance(c, BeginFusion) and c.fusion_entity_id == eid]
    raise Desync(f"直せない手 {t}")


def choices_for(env, s, me, a):
    """自分のエンジンの choose・mode・mulligan を、SWB-RL の選択肢の id の列に直す"""
    req = env.core.state.pending_choice
    if req is None:
        raise Desync(f"SWB-RL に選択待ちが無いのに {a['type']}")
    if a["type"] == "mulligan":
        hand = [h["iid"] for h in s["players"][me]["hand"]]
        mask = sum(1 << hand.index(i) for i in a["swap"])
        return [f"mulligan:{mask}"]
    if a["type"] == "mode":
        return [req.options[a["index"]].option_id]
    ids = []
    for iid in a["targets"]:
        kind, x = their_entity(env, board_pos(s, iid))
        opt = next((o for o in req.options if (kind == "entity" and o.entity_id == x)
                    or (kind == "leader" and o.entity_id is None and o.leader_player_index == x)), None)
        if opt is None:
            raise Desync("選んだ対象が SWB-RL の選択肢に無い")
        ids.append(opt.option_id)
    return ids


def from_command(env, s, cmd):
    """SWB-RL の操作（Choose 以外）を自分のエンジンの手に直す"""
    from swb.engine.commands import (ActivateAmulet, Attack, BeginFusion, EndTurn, Evolve, PlayCard, SuperEvolve,
                                     UseExtraPP)
    me = cmd.player_index
    board = s["players"][me]["board"]
    pos = {e.entity_id: i for i, e in enumerate(env.players[me].board)}
    if isinstance(cmd, EndTurn):
        return {"type": "endTurn"}
    if isinstance(cmd, UseExtraPP):
        return {"type": "extraPp"}
    if isinstance(cmd, PlayCard):
        return {"type": "play", "iid": s["players"][me]["hand"][cmd.hand_index]["iid"]}
    if isinstance(cmd, (Evolve, SuperEvolve)):
        return {"type": "evolve" if isinstance(cmd, Evolve) else "superEvolve", "iid": board[pos[cmd.unit_id]]["iid"]}
    if isinstance(cmd, ActivateAmulet):
        return {"type": "act", "iid": board[pos[cmd.amulet_id]]["iid"]}
    if isinstance(cmd, Attack):
        if cmd.target_id is None:
            target = "leader"
        else:
            opp = {e.entity_id: i for i, e in enumerate(env.players[1 - me].board)}
            target = s["players"][1 - me]["board"][opp[cmd.target_id]]["iid"]
        return {"type": "attack", "attacker": board[pos[cmd.attacker_id]]["iid"], "target": target}
    if isinstance(cmd, BeginFusion):
        raise Desync("相手の融合は未対応")
    raise Desync(f"直せない操作 {cmd}")


def pending_to_ours(s, env, req, picked):
    """SWB-RL で選び終えた選択肢の列を、自分のエンジンの選択待ちへの手に直す"""
    if req.continuation_id == "match_mulligan":
        mask = int(picked[0].option_id.split(":")[1])
        hand = s["players"][req.player_index]["hand"]
        return {"type": "mulligan", "player": req.player_index,
                "swap": [h["iid"] for i, h in enumerate(hand) if mask >> i & 1]}
    pend = s.get("pending")
    if pend and pend["kind"] == "mode":
        return {"type": "mode", "index": [o.option_id for o in req.options].index(picked[0].option_id)}
    return {"type": "choose", "targets": [our_iid(s, env, o) for o in picked]}


def play_game(g, args, trainer, serve, decks, ours_seat):
    import numpy as np
    from swb.engine import ShadowverseEnv
    from swb.engine.commands import Choose
    from swb.rl.evaluation import _RecurrentPolicy

    d0, d1 = decks
    t = trainer
    env = ShadowverseEnv(d0.build(t.assets.catalog), d1.build(t.assets.catalog), class_a=d0.class_id,
                         class_b=d1.class_id, seed=g, rulebook=t.assets.rulebook, card_resolver=t.assets.catalog.resolve,
                         observation_version=t.config.observation_version, card_vocabulary=t.assets.catalog.card_vocabulary,
                         max_agent_steps=args.max_steps, training_mode=True, training_event_history_limit=4096,
                         validate_invariants=False, match_setup=t.config.match_setup)
    _, info = env.reset(seed=g)
    policy = _RecurrentPolicy(t.model, t.flattener, t.device, t.config.observation_version)
    policy.reset()
    ids = [[str(c.card_id) for c in d.build(t.assets.catalog)] for d in decks]
    # 先攻が同じになるシードを探す（自分のエンジンの先攻はシードで決まる）
    first = env.core.state.active_player
    s = next(st for st in (serve(cmd="create", decks=ids, seed=g * 1000 + k)["state"] for k in range(64))
             if st["first"] == first)

    def settle():
        """手札の中身を揃え、どちらにも選択待ちが無ければ見えている情報を比べる"""
        quiet = env.core.state.pending_choice is None and s.get("pending") is None
        for p in (0, 1):
            sync_hand(s, p, their_hand(env, p), STATS, strict=quiet)
        if quiet:
            compare(s, env, STATS)

    settle()
    todo, after, picked, steps, our_ms = [], None, [], 0, 0.0
    while not env.terminated and not env.truncated:
        pl = env.decision_player
        req = env.core.state.pending_choice
        if pl == ours_seat:
            if not todo:
                t0 = time.perf_counter()
                a = serve(cmd="think", state=s, topK=1)["chosen"]
                our_ms += (time.perf_counter() - t0) * 1000
                if a["type"] in ("choose", "mode", "mulligan"):
                    todo = [Choose(pl, x) for x in choices_for(env, s, pl, a)]
                else:
                    cands = to_commands(env, s, pl, a)
                    if not cands:
                        raise Desync(f"自分の手 {a} が SWB-RL では打てない")
                    STATS["modeGuess"] += len(cands) > 1
                    todo = cands[:1]
                after = serve(cmd="apply", state=s, action=a)["state"]
            cmd = todo.pop(0)
            idx = env._encode_command(cmd)
            if idx is None or not env.action_mask()[idx]:
                raise Desync(f"SWB-RL が受け付けない操作 {cmd}")
            info = env.step(idx).info
            if not todo:
                s = after
                settle()
        else:
            idx = policy.action(env, pl, np.asarray(info["action_mask"], dtype=np.int8))
            cmd = env._decode_action(idx)
            if isinstance(cmd, Choose):
                picked.append(next(o for o in req.options if o.option_id == cmd.option_id))
            info = env.step(idx).info
            if isinstance(cmd, Choose):
                now = env.core.state.pending_choice
                if now is not None and now.request_id == req.request_id:
                    continue  # 同じ選択の続き（複数の対象）
                a = pending_to_ours(s, env, req, picked)
                picked = []
            else:
                a = from_command(env, s, cmd)
            s = serve(cmd="apply", state=s, action=a)["state"]
            settle()
        steps += 1
    winner = env.winner
    return {"g": g, "decks": [d0.name, d1.name], "ours": ours_seat, "winner": winner, "turns": env.turn,
            "steps": steps, "oursMs": round(our_ms), "score": 0.5 if winner is None else float(winner == ours_seat)}


STATS = collections.Counter()


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--swbrl", required=True, type=Path, help="SWB-RL を clone した場所（リリースの active を展開済み）")
    ap.add_argument("--svwb", required=True, help="svwb の実行ファイル（リリースビルド）")
    ap.add_argument("--model", default="seed_20260903", help="generation_001 の系列（seed_20260903〜08）")
    ap.add_argument("--opts", default="{}", help="こちらの探索 AI の設定（svwb serve --opts）")
    ap.add_argument("--games", type=int, default=20)
    ap.add_argument("--start", type=int, default=0)
    ap.add_argument("--max-steps", type=int, default=512)
    ap.add_argument("--out", default=None, help="1 試合 1 行の JSONL")
    args = ap.parse_args()

    trainer = load_swbrl(args.swbrl, args.model)
    from swb.rl import fixed_decks
    names = sorted(n for n in fixed_decks.fixed_training_deck_names() if n.startswith("international"))
    decks = [fixed_decks.get_fixed_training_deck(n) for n in names]
    serve = Serve(args.svwb, args.opts, 1)
    out = open(args.out, "a", encoding="utf-8") if args.out else None
    score, counted, desync = 0.0, 0, 0
    try:
        for g in range(args.start, args.start + args.games):
            n = len(decks)
            pair = (decks[g // 2 % n], decks[(g // 2 // n + g // 2) % n])
            ours = g % 2
            t0 = time.perf_counter()
            try:
                r = play_game(g, args, trainer, serve, pair, ours)
                score += r["score"]
                counted += 1
            except Desync as e:
                desync += 1
                r = {"g": g, "decks": [pair[0].name, pair[1].name], "ours": ours, "desync": str(e)}
            r["sec"] = round(time.perf_counter() - t0, 1)
            print(json.dumps(r, ensure_ascii=False), flush=True)
            if out:
                out.write(json.dumps(r, ensure_ascii=False) + "\n")
    finally:
        serve.close()
        if out:
            out.close()
    rate = score / counted if counted else float("nan")
    print(f"こちらの勝率 {rate:.3f}（数えた試合 {counted}、同期外れ {desync}）。食い違いの数 {dict(STATS)}", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
