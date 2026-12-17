#!/usr/bin/env python3
"""
小型 Entity Transformer ＋ Pointer 型 Policy Head（Phase 2 基盤）。

設計方針:
- シャドウバースの盤面・手札は順序非依存の集合（Set）であり、2D CNN の空間局所性は持たない。
- カード 1 枚＝1 トークン（自分の手札最大 9・自分の場最大 5・相手の場最大 5・クレスト・
  グローバル状態＋山札/墓地サマリーで合計 L <= 32 トークン）として Self-Attention で
  カード間の相互作用（コンボ・トレード・除去と守護の噛み合い）を直接抽出する。
- 各カードトークンは「カード ID 残差埋め込み ＋ 静的カード属性（data/cards.json）＋ 動的状態」
  の和で表現し、新弾カードへのゼロショット転移を効かせる。
- 出力は Value Head（TD(λ) 互換: a * s + c + z）と
  Pointer Policy Head（action_type × src_token × dst_token の双線形スコア）のデュアルヘッド。
"""

from __future__ import annotations

import argparse
import functools
import glob
import hashlib
import json
import math
import os
import struct
import time
from dataclasses import dataclass, fields
from typing import Any

import numpy as np
import torch
import torch.nn as nn
import torch.nn.functional as F

from td_train_gpu import (
    PHASE_OF,
    RES_ZONES,
    RulesCheck,
    auc_np,
    bce_np,
    expand_data_files,
    holdout_loss,
    is_holdout_game,
    lambda_returns,
    load_model_file,
    report,
)

# ゾーン種別 ID（トークン種別埋め込み用）
ZONE_PAD = 0
ZONE_GLOBAL = 1
ZONE_MY_HAND = 2
ZONE_MY_BOARD = 3
ZONE_OPP_BOARD = 4
ZONE_MY_CREST = 5
ZONE_OPP_CREST = 6
ZONE_OPP_REVEALED = 7
ZONE_MY_DECK_SUM = 8
ZONE_MY_GRAVE_SUM = 9
ZONE_OPP_GRAVE_SUM = 10
NUM_TOKEN_ZONES = 11

# Pointer Policy Head 用の行動種別
ACTION_END_TURN = 0
ACTION_PLAY_CARD = 1
ACTION_ATTACK = 2
ACTION_EVOLVE = 3
ACTION_SUPER_EVOLVE = 4
ACTION_ACT = 5
ACTION_FUSE = 6
ACTION_EXTRA_PP = 7
# 選択待ちの手（2026-12-17。entitynet.rs の encode_action_pointer と同じ番号）: Choose は 8、Mode は 9〜12（0〜3 番目以降）
ACTION_CHOOSE = 8
ACTION_MODE = 9
NUM_ACTION_TYPES = 13

# 局面の種類（td_train_gpu.py の PHASE_OF の続き）: ターンの途中の手の局面（自己対戦の --policy 2 の "pol"）。
# Policy だけを学び、勝敗の学習・TD の鎖・確かめ用の損失には入れない
PHASE_POLICY_ONLY = 3

# 動的エンティティ特徴の次元（rust/engine/src/ai/entitynet.rs と同じ並び）:
# [is_follower, atk/5, def/5, dmg/5, evolved, super_evolved, boost/5, countdown/3, sigils/3,
#  ward, storm, rush, bane, drain, ambush, intimidate, barrier, aura, extra_atk, cannot_atk,
#  20〜26（場のカード。2026-12-11）: silenced, lost_last_words（手札も）, crystal, no_attack, evidence/3, cycle/3, used_options/3,
#  27〜30（手札。2026-12-11）: コストの下がり/5, 攻撃力のバフ/5, 体力のバフ/5, 奥義ゲージ/5]
# .etbin の meta の "dyn_dim" に書く（無ければ 20 として読む）
ENTITY_DYN_DIM = 31

# 静的カード属性の次元（data/cards.json から事前構築）:
# [cost/10, base_atk/10, base_def/10, is_follower, is_spell, is_amulet,
#  class_onehot(8)] = 14
CARD_STATIC_DIM = 14

MAX_TOKENS = 32  # [0]: Global, [1..31]: エンティティトークン（手札・場・クレスト・公開手札）
NUM_SUMMARY_TOKENS = 3  # 17ゾーンサマリー（myDeck, myGrave, oppGrave）
# 1 局面あたりの最大候補合法手数（Pointer Policy 学習用。選んだ手がこれより後ろの局面は Policy を学ばない）。
# ターンの途中は場が広いと 32 を超えるので 64 にした（2026-12-17）
MAX_POLICY_ACTIONS = 64
MAX_BELIEF_CARDS = 12    # 相手手札の最大ユニークカード数（Opponent Belief 補助タスク用）

KW_INDEX = {
    "ward": 9,
    "storm": 10,
    "rush": 11,
    "bane": 12,
    "drain": 13,
    "ambush": 14,
    "intimidate": 15,
    "barrier": 16,
    "aura": 17,
}

CLASS_INDEX = {
    "neutral": 0,
    "elf": 1,
    "royal": 2,
    "witch": 3,
    "dragon": 4,
    "nightmare": 5,
    "bishop": 6,
    "nemesis": 7,
}


def build_static_card_table(
    vocab: list[str],
    cards_json_path: str | None,
) -> np.ndarray:
    """vocab に対応する静的カード属性テーブル [len(vocab)+1, CARD_STATIC_DIM] を作る（index 0 は PAD/UNK）。"""
    table = np.zeros((len(vocab) + 1, CARD_STATIC_DIM), dtype=np.float32)
    if not cards_json_path or not os.path.exists(cards_json_path):
        return table
    with open(cards_json_path, "r", encoding="utf-8") as f:
        cards = json.load(f)
    by_id: dict[str, dict[str, Any]] = {}
    if isinstance(cards, list):
        for c in cards:
            cid = str(c.get("id", ""))
            if cid:
                by_id[cid] = c
    elif isinstance(cards, dict):
        for cid, c in cards.items():
            by_id[str(cid)] = c

    for i, cid in enumerate(vocab):
        c = by_id.get(cid)
        if not c:
            continue
        row = table[i + 1]
        row[0] = float(c.get("cost", 0)) / 10.0
        row[1] = float(c.get("atk", c.get("attack", 0)) or 0) / 10.0
        row[2] = float(c.get("def", c.get("defense", 0)) or 0) / 10.0
        ctype = str(c.get("type", "")).lower()
        row[3] = 1.0 if ctype == "follower" else 0.0
        row[4] = 1.0 if ctype == "spell" else 0.0
        row[5] = 1.0 if ctype == "amulet" else 0.0
        cls = str(c.get("class", c.get("clan", ""))).lower()
        if cls in CLASS_INDEX:
            row[6 + CLASS_INDEX[cls]] = 1.0
    return table


class PointerPolicyHead(nn.Module):
    """
    行動種別 × ソースエンティティ × ターゲットエンティティ の双線形 Pointer Attention ヘッド。
    カード種数が増えても出力層を変更せず、任意の合法手集合をスコアリングできる。
    """

    def __init__(self, d_model: int, d_head: int = 64) -> None:
        super().__init__()
        self.d_head = d_head
        self.scale = 1.0 / math.sqrt(d_head)
        self.type_emb = nn.Embedding(NUM_ACTION_TYPES, d_model)
        self.q_proj = nn.Linear(d_model, d_head)
        self.k_proj = nn.Linear(d_model, d_head)
        self.mlp = nn.Sequential(
            nn.Linear(d_model * 3, d_model),
            nn.GELU(approximate="tanh"),  # Rust の推論（entitynet.rs の gelu）と同じ式
            nn.Linear(d_model, 1),
        )

    def forward(
        self,
        h: torch.Tensor,          # [B, L, D]
        action_type: torch.Tensor,  # [B, A] int64
        src_idx: torch.Tensor,      # [B, A] int64 (0..L-1)
        dst_idx: torch.Tensor,      # [B, A] int64 (0..L-1)
    ) -> torch.Tensor:
        """各候補行動のロジット [B, A] を返す。"""
        b, a = action_type.shape
        d = h.size(-1)
        batch_idx = torch.arange(b, device=h.device).unsqueeze(1).expand(b, a)

        h_src = h[batch_idx, src_idx]       # [B, A, D]
        h_dst = h[batch_idx, dst_idx]       # [B, A, D]
        t_emb = self.type_emb(action_type)  # [B, A, D]

        q = self.q_proj(h_src + t_emb)      # [B, A, d_head]
        k = self.k_proj(h_dst)              # [B, A, d_head]
        bilinear = (q * k).sum(dim=-1) * self.scale

        h_global = h[:, 0:1, :].expand(b, a, d)
        mlp_in = torch.cat([h_global + t_emb, h_src, h_dst], dim=-1)
        unary = self.mlp(mlp_in).squeeze(-1)
        return bilinear + unary


class EntityTransformerNet(nn.Module):
    """
    小型 Entity Transformer（Value Head ＋ Pointer Policy Head）。
    最大 L <= 32 トークンの集合を Pre-LN Self-Attention で処理する。
    """

    def __init__(
        self,
        vocab_size: int,
        n_scalars: int,
        d_model: int = 128,
        n_heads: int = 4,
        n_layers: int = 2,
        dropout: float = 0.0,
        static_card_table: np.ndarray | None = None,
        init_a: float = 0.05,
        init_c: float = 0.0,
        fit_a: bool = True,
    ) -> None:
        super().__init__()
        self.vocab_size = vocab_size
        self.n_scalars = n_scalars
        self.d_model = d_model

        # index 0 は PAD/UNK
        self.card_emb = nn.Embedding(vocab_size + 1, d_model, padding_idx=0)
        self.zone_emb = nn.Embedding(NUM_TOKEN_ZONES, d_model, padding_idx=ZONE_PAD)
        self.static_proj = nn.Linear(CARD_STATIC_DIM, d_model, bias=False)
        self.dyn_proj = nn.Linear(ENTITY_DYN_DIM, d_model)
        self.global_proj = nn.Linear(n_scalars, d_model)
        self.in_norm = nn.LayerNorm(d_model)

        if static_card_table is not None:
            buf = torch.tensor(static_card_table, dtype=torch.float32)
        else:
            buf = torch.zeros(vocab_size + 1, CARD_STATIC_DIM, dtype=torch.float32)
        self.register_buffer("static_table", buf)

        enc_layer = nn.TransformerEncoderLayer(
            d_model=d_model,
            nhead=n_heads,
            dim_feedforward=d_model * 2,
            dropout=dropout,
            # Rust の推論（entitynet.rs の gelu）と同じ tanh 近似
            activation=functools.partial(F.gelu, approximate="tanh"),
            batch_first=True,
            norm_first=True,
        )
        self.encoder = nn.TransformerEncoder(
            enc_layer, num_layers=n_layers, enable_nested_tensor=False
        )
        self.out_norm = nn.LayerNorm(d_model)

        # Value Head: Global トークン + エンティティ Mean Pool -> スカラー補正 z
        self.value_head = nn.Sequential(
            nn.Linear(d_model * 2, d_model),
            nn.GELU(approximate="tanh"),  # Rust の推論と同じ式
            nn.Linear(d_model, 1),
        )
        # 初期状態では補正 0 付近から開始して学習を安定化
        nn.init.zeros_(self.value_head[-1].weight)
        nn.init.zeros_(self.value_head[-1].bias)

        # Pointer Policy Head
        self.policy_head = PointerPolicyHead(d_model=d_model, d_head=max(32, d_model // 2))

        # Opponent Belief Head（補助タスク: Global 表現から相手手札の各カード所持確率を予測）
        self.belief_head = nn.Linear(d_model, vocab_size)

        self.a = nn.Parameter(torch.tensor(float(init_a), dtype=torch.float32), requires_grad=fit_a)
        self.c = nn.Parameter(torch.tensor(float(init_c), dtype=torch.float32))

    def encode_tokens(
        self,
        card_ids: torch.Tensor,   # [B, L] int64 (index 0 は Global/PAD)
        zone_ids: torch.Tensor,   # [B, L] int64
        dyn_feat: torch.Tensor,   # [B, L, ENTITY_DYN_DIM] float32
        token_mask: torch.Tensor, # [B, L] bool (True = 有効トークン)
        scalars: torch.Tensor,    # [B, n_scalars] float32
        summary_vecs: torch.Tensor | None = None,  # [B, 3, D] 事前計算済み 17 ゾーンサマリー（任意）
        summary_mask: torch.Tensor | None = None,  # [B, 3] bool
    ) -> torch.Tensor:
        """トークン列を Transformer Encoder に通し、文脈化表現 h [B, L(+3), D] を返す。"""
        static_f = self.static_table[card_ids]
        x = (
            self.card_emb(card_ids)
            + self.zone_emb(zone_ids)
            + self.static_proj(static_f)
            + self.dyn_proj(dyn_feat)
        )
        # トークン 0 は Global（スカラー状態）表現で上書き
        g_tok = self.global_proj(scalars) + self.zone_emb(
            torch.full((scalars.size(0),), ZONE_GLOBAL, dtype=torch.long, device=scalars.device)
        )
        x = torch.cat([g_tok.unsqueeze(1), x[:, 1:, :]], dim=1)

        if summary_vecs is not None and summary_mask is not None:
            # サマリートークン 3 つ（myDeck, myGrave, oppGrave）を末尾に連結
            z_ids = torch.tensor(
                [ZONE_MY_DECK_SUM, ZONE_MY_GRAVE_SUM, ZONE_OPP_GRAVE_SUM],
                dtype=torch.long,
                device=x.device,
            )
            s_tok = summary_vecs + self.zone_emb(z_ids).unsqueeze(0) + self.dyn_proj.bias
            x = torch.cat([x, s_tok], dim=1)
            token_mask = torch.cat([token_mask, summary_mask], dim=1)

        x = self.in_norm(x)

        pad_mask = ~token_mask  # TransformerEncoder は True を無視
        h = self.encoder(x, src_key_padding_mask=pad_mask)
        return self.out_norm(h)

    def compute_summary_vecs(
        self,
        sum_idx: torch.Tensor,     # [nnz] int64 (1..vocab_size)
        sum_w: torch.Tensor,       # [nnz] float32
        sum_off: torch.Tensor,     # [B * 3] int64
        batch_size: int,
    ) -> torch.Tensor:
        """myDeck / myGrave / oppGrave の各ゾーン内カード埋め込み（静的属性合成済み）の加重平均 [B, 3, D] を計算する。"""
        fused = self.card_emb.weight + self.static_proj(self.static_table)
        if sum_idx.numel() == 0:
            return torch.zeros(batch_size, NUM_SUMMARY_TOKENS, self.d_model, device=fused.device, dtype=fused.dtype)
        bag = F.embedding_bag(sum_idx, fused, offsets=sum_off, per_sample_weights=sum_w, mode="sum")
        return bag.view(batch_size, NUM_SUMMARY_TOKENS, self.d_model)

    def belief_from_hidden(self, h: torch.Tensor) -> torch.Tensor:
        """Global トークンから相手手札の各カード所持ロジット [B, vocab_size] を返す。"""
        return self.belief_head(h[:, 0, :])

    def value_from_hidden(
        self,
        h: torch.Tensor,
        token_mask: torch.Tensor,
        s: torch.Tensor,
    ) -> torch.Tensor:
        """文脈化表現 h から勝率ロジット (a * s + c + z) を計算する。"""
        h_global = h[:, 0, :]
        ent_mask = token_mask[:, 1:].unsqueeze(-1).to(h.dtype)
        denom = ent_mask.sum(dim=1).clamp(min=1.0)
        h_pool = (h[:, 1:, :] * ent_mask).sum(dim=1) / denom
        z = self.value_head(torch.cat([h_global, h_pool], dim=-1)).squeeze(-1)
        return self.a * s + self.c + z

    def forward(
        self,
        card_ids: torch.Tensor,
        zone_ids: torch.Tensor,
        dyn_feat: torch.Tensor,
        token_mask: torch.Tensor,
        scalars: torch.Tensor,
        s: torch.Tensor,
        summary_vecs: torch.Tensor | None = None,
        summary_mask: torch.Tensor | None = None,
    ) -> torch.Tensor:
        h = self.encode_tokens(card_ids, zone_ids, dyn_feat, token_mask, scalars, summary_vecs, summary_mask)
        full_mask = torch.cat([token_mask, summary_mask], dim=1) if summary_mask is not None else token_mask
        return self.value_from_hidden(h, full_mask, s)

    def forward_with_policy(
        self,
        card_ids: torch.Tensor,
        zone_ids: torch.Tensor,
        dyn_feat: torch.Tensor,
        token_mask: torch.Tensor,
        scalars: torch.Tensor,
        s: torch.Tensor,
        action_type: torch.Tensor,
        src_idx: torch.Tensor,
        dst_idx: torch.Tensor,
        summary_vecs: torch.Tensor | None = None,
        summary_mask: torch.Tensor | None = None,
    ) -> tuple[torch.Tensor, torch.Tensor]:
        """Value ロジット [B] と Pointer Policy ロジット [B, A] を同時計算する。"""
        h = self.encode_tokens(card_ids, zone_ids, dyn_feat, token_mask, scalars, summary_vecs, summary_mask)
        full_mask = torch.cat([token_mask, summary_mask], dim=1) if summary_mask is not None else token_mask
        v_logit = self.value_from_hidden(h, full_mask, s)
        p_logit = self.policy_head(h, action_type, src_idx, dst_idx)
        return v_logit, p_logit


ETBIN_MAGIC = b"SVWB_ET1"


def save_etbin(
    path: str,
    net: EntityTransformerNet,
    vocab: list[str],
    zones: list[str],
    scalars: list[str],
    base_weights: dict[str, Any] | None = None,
    dtype: str = "f16",
    include_policy: bool = False,
) -> None:
    """EntityTransformerNet を Rust ネイティブ推論用バイナリ (.etbin, SVWB_ET1) に書き出す。"""
    if dtype == "f32":
        dtype_code = 1
        np_dtype = np.float32
    elif dtype == "f16":
        dtype_code = 2
        np_dtype = np.float16
    else:
        raise ValueError(f"未対応の dtype: {dtype}")

    enc_layers = list(net.encoder.layers)
    n_heads = int(enc_layers[0].self_attn.num_heads)
    d_ff = int(enc_layers[0].linear1.out_features)
    meta = {
        "kind": "entity-transformer",
        "version": 1,
        "vocab": vocab,
        "zones": zones,
        "scalars": scalars,
        "d_model": int(net.d_model),
        "n_heads": n_heads,
        "n_layers": len(enc_layers),
        "d_ff": d_ff,
        "dyn_dim": ENTITY_DYN_DIM,
        "a": float(net.a.item()),
        "c": float(net.c.item()),
        "has_policy": bool(include_policy),
        "policy_d_head": int(net.policy_head.d_head),
        "n_action_types": int(net.policy_head.type_emb.num_embeddings),
        "baseWeights": base_weights or {},
    }
    meta_bytes = json.dumps(meta, separators=(",", ":")).encode("utf-8")
    header = ETBIN_MAGIC + bytes([dtype_code, 0, 0, 0]) + struct.pack("<I", len(meta_bytes))

    def dump(t: torch.Tensor) -> bytes:
        return t.detach().cpu().contiguous().numpy().astype(np_dtype, copy=False).tobytes()

    # 静的カード埋め込みは card_emb + static_proj(static_table) を事前合成して書き出す（推論時の行列積を削減）
    with torch.no_grad():
        fused_card_emb = net.card_emb.weight + net.static_proj(net.static_table)

    chunks: list[bytes] = [
        header,
        meta_bytes,
        dump(fused_card_emb),                 # [vocab+1, d]
        dump(net.zone_emb.weight),            # [NUM_TOKEN_ZONES, d]
        dump(net.dyn_proj.weight),            # [d, ENTITY_DYN_DIM]
        dump(net.dyn_proj.bias),              # [d]
        dump(net.global_proj.weight),         # [d, n_scalars]
        dump(net.global_proj.bias),           # [d]
        dump(net.in_norm.weight),             # [d]
        dump(net.in_norm.bias),               # [d]
    ]
    for layer in enc_layers:
        chunks.extend([
            dump(layer.norm1.weight),
            dump(layer.norm1.bias),
            dump(layer.self_attn.in_proj_weight),  # [3*d, d]
            dump(layer.self_attn.in_proj_bias),    # [3*d]
            dump(layer.self_attn.out_proj.weight), # [d, d]
            dump(layer.self_attn.out_proj.bias),   # [d]
            dump(layer.norm2.weight),
            dump(layer.norm2.bias),
            dump(layer.linear1.weight),            # [d_ff, d]
            dump(layer.linear1.bias),              # [d_ff]
            dump(layer.linear2.weight),            # [d, d_ff]
            dump(layer.linear2.bias),              # [d]
        ])
    chunks.extend([
        dump(net.out_norm.weight),
        dump(net.out_norm.bias),
        dump(net.value_head[0].weight),       # [d, 2*d]
        dump(net.value_head[0].bias),         # [d]
        dump(net.value_head[2].weight),       # [1, d]
        dump(net.value_head[2].bias),         # [1]
    ])
    if include_policy:
        ph = net.policy_head
        chunks.extend([
            dump(ph.type_emb.weight),         # [n_action_types, d]
            dump(ph.q_proj.weight),           # [d_head, d]
            dump(ph.q_proj.bias),             # [d_head]
            dump(ph.k_proj.weight),           # [d_head, d]
            dump(ph.k_proj.bias),             # [d_head]
            dump(ph.mlp[0].weight),           # [d, 3*d]
            dump(ph.mlp[0].bias),             # [d]
            dump(ph.mlp[2].weight),           # [1, d]
            dump(ph.mlp[2].bias),             # [1]
        ])

    out_dir = os.path.dirname(os.path.abspath(path))
    if out_dir:
        os.makedirs(out_dir, exist_ok=True)
    with open(path, "wb") as f:
        for ch in chunks:
            f.write(ch)


@dataclass
class EntityDataset:
    card_ids: np.ndarray    # int16, [N, MAX_TOKENS]
    zone_ids: np.ndarray    # uint8, [N, MAX_TOKENS]
    dyn_feat: np.ndarray    # float16, [N, MAX_TOKENS, ENTITY_DYN_DIM]
    token_mask: np.ndarray  # uint8, [N, MAX_TOKENS]
    scalars: np.ndarray     # float32, [N, n_scalars]
    s: np.ndarray           # float32, [N]
    next_idx: np.ndarray    # int32, [N]
    outcome: np.ndarray     # float32, [N]
    explored: np.ndarray    # uint8, [N]
    holdout: np.ndarray     # uint8, [N]
    phase: np.ndarray       # uint8, [N]
    anchor: np.ndarray      # int32, [N]
    weight: np.ndarray      # float32, [N]
    # Pointer Policy 教師データ（--policy 1 の局面のみ有効。pol_target < 0 は Policy なし）
    pol_type: np.ndarray    # uint8, [N, MAX_POLICY_ACTIONS]
    pol_src: np.ndarray     # uint8, [N, MAX_POLICY_ACTIONS]
    pol_dst: np.ndarray     # uint8, [N, MAX_POLICY_ACTIONS]
    pol_mask: np.ndarray    # uint8, [N, MAX_POLICY_ACTIONS]
    pol_target: np.ndarray  # int16, [N] (-1 = なし)
    n_policy_samples: int
    # 17 ゾーンサマリー（各局面 3 バケット: myDeck, myGrave, oppGrave の CSR）
    sum_off: np.ndarray     # int64, [N * 3 + 1]
    sum_idx: np.ndarray     # int64, [nnz] (1..vocab_size)
    sum_w: np.ndarray       # float32, [nnz] (各バケット内で合計 1.0 に正規化)
    sum_mask: np.ndarray    # uint8, [N, 3]
    # Opponent Belief 教師データ（--belief 1 の局面のみ有効）
    oh_ids: np.ndarray      # int16, [N, MAX_BELIEF_CARDS] (-1 = PAD)
    oh_has: np.ndarray      # uint8, [N]
    n_belief_samples: int
    n_games: int
    n_iv_pairs: int
    rules: str = "指紋なし"  # 記録のルールの指紋（RulesCheck が確かめた 1 種類。キャッシュにも保存する）
    # 推論の値（svwb td selfplay --etCheck の "ze"・"zp"）のある局面だけ（無ければ None）。
    # scripts/test_entity_parity.py が、記録から作った特徴量で同じ値になるかを確かめる
    check_idx: np.ndarray | None = None  # int64, [K] 局面の添字
    check_z: np.ndarray | None = None    # float32, [K] 推論の補正の値（評価の点数の単位）
    check_p: np.ndarray | None = None    # float32, [K, MAX_POLICY_ACTIONS] 推論の Policy のロジット（無い所は NaN）


def entity_cache_fingerprint(files: list[str], meta: dict[str, Any]) -> str:
    """ソースファイル群・読み込み条件・このスクリプトの中身からキャッシュの指紋を作る
    （特徴量の作り方を変えたら古いキャッシュを使わないよう、スクリプトの中身も含める）"""
    h = hashlib.sha256()
    with open(__file__, "rb") as f:
        h.update(f.read())
    body = dict(meta)
    body["files"] = [[os.path.abspath(p), os.path.getsize(p), int(os.path.getmtime(p))] for p in files]
    h.update(json.dumps(body, sort_keys=True, separators=(",", ":")).encode("utf-8"))
    return h.hexdigest()


def save_entity_cache(path: str, d: EntityDataset, fingerprint: str) -> None:
    """EntityDataset を非圧縮 .npz として書き出す（配列はそのまま、数と文字列は _meta の JSON に）"""
    out_dir = os.path.dirname(os.path.abspath(path))
    if out_dir:
        os.makedirs(out_dir, exist_ok=True)
    arrays: dict[str, np.ndarray] = {}
    meta: dict[str, Any] = {}
    for f in fields(d):
        val = getattr(d, f.name)
        if isinstance(val, np.ndarray):
            arrays[f.name] = val
        else:
            meta[f.name] = val
    np.savez(
        path,
        **arrays,
        _meta=np.asarray([json.dumps(meta, ensure_ascii=False)]),
        _fingerprint=np.asarray([fingerprint]),
    )


def load_entity_cache(path: str, fingerprint: str) -> EntityDataset | None:
    """キャッシュ .npz を読む。無い・指紋が違う・形が違えば None"""
    if not os.path.exists(path):
        return None
    try:
        with np.load(path, allow_pickle=False) as z:
            if str(z["_fingerprint"][0]) != fingerprint:
                return None
            meta = json.loads(str(z["_meta"][0]))
            kw = {f.name: (z[f.name] if f.name in z.files else meta[f.name]) for f in fields(EntityDataset)}
        return EntityDataset(**kw)
    except (OSError, KeyError, ValueError):
        return None


# GPU VRAM に常駐させる局面ごとの配列（ミニバッチはここから index_select で切り出す）
_RESIDENT_FIELDS = ("card_ids", "zone_ids", "dyn_feat", "token_mask", "scalars", "s", "weight")


class EntityBatcher:
    """局面の添字からミニバッチのテンソル (card_ids, zone_ids, dyn_feat, token_mask, scalars, s, weight) を作る。
    GPU 常駐なら全局面の配列を VRAM に置いて切り出し、そうでなければ NumPy から都度転送する（値はどちらも同じ）"""

    def __init__(self, d: EntityDataset, device: torch.device, mode: str) -> None:
        self.d = d
        self.device = device
        self.gpu: dict[str, torch.Tensor] | None = None
        if device.type != "cuda" or mode == "off":
            return
        need = sum(getattr(d, k).nbytes for k in _RESIDENT_FIELDS)
        if mode == "auto":
            free_bytes, _ = torch.cuda.mem_get_info(device)
            # 学習の活性化・最適化の状態のための余裕を残す
            if need > int(free_bytes * 0.6):
                return
        self.gpu = {k: torch.from_numpy(np.ascontiguousarray(getattr(self.d, k))).to(device) for k in _RESIDENT_FIELDS}
        print(f"GPU VRAM 常駐モード: 有効 ({need / (1024 * 1024):.1f} MB)", flush=True)

    def take(self, ids: np.ndarray) -> tuple[torch.Tensor, ...]:
        dev = self.device
        if self.gpu is not None:
            ids_t = torch.from_numpy(ids).to(dev, dtype=torch.long)
            g = {k: v.index_select(0, ids_t) for k, v in self.gpu.items()}
        else:
            g = {k: torch.from_numpy(getattr(self.d, k)[ids]).to(dev, non_blocking=True) for k in _RESIDENT_FIELDS}
        return (
            g["card_ids"].long(),
            g["zone_ids"].long(),
            g["dyn_feat"].float(),
            g["token_mask"].bool(),
            g["scalars"],
            g["s"],
            g["weight"],
        )


def _fill_board_card_dyn(dst: np.ndarray, bc: dict[str, Any]) -> None:
    """td selfplay の 'b' 要素 1 件から ENTITY_DYN_DIM を埋める。"""
    if "a" in bc or "d" in bc:
        dst[0] = 1.0  # is_follower
        dst[1] = float(bc.get("a", 0)) / 5.0
        d_val = float(bc.get("d", 0))
        md_val = float(bc.get("md", d_val))
        dst[2] = d_val / 5.0
        dst[3] = max(0.0, md_val - d_val) / 5.0
        ev = int(bc.get("e", 0))
        dst[4] = 1.0 if ev == 1 else 0.0
        dst[5] = 1.0 if ev == 2 else 0.0
        # td.rs の write_board_card: "ma" は攻撃できる回数（1 なら書かない）、"na" は攻撃できない（entitynet.rs と同じく回数 − 1）
        dst[18] = float(bc.get("ma", 1)) - 1.0
        dst[19] = 1.0 if bc.get("na") else 0.0
    else:
        dst[7] = float(bc.get("cd", 0)) / 3.0
        dst[8] = float(bc.get("sg", 0)) / 3.0
    # td.rs の write_board_card（2026-12-11 に足した項目。entitynet.rs・valuenet.rs の board_state_features と同じ値）
    dst[20] = 1.0 if bc.get("sl") else 0.0
    dst[21] = 1.0 if bc.get("ll") else 0.0
    dst[22] = 1.0 if bc.get("cr") else 0.0
    dst[23] = 1.0 if bc.get("nx") else 0.0
    dst[24] = float(bc.get("ev", 0)) / 3.0
    dst[25] = float(bc.get("cy", 0)) / 3.0
    dst[26] = float(bc.get("uo", 0)) / 3.0
    for kw in bc.get("k", ()):
        idx = KW_INDEX.get(kw)
        if idx is not None:
            dst[idx] = 1.0


def load_entity_data(
    files: list[str],
    vocab: list[str],
    zones: list[str],
    n_scalars: int,
    holdout: float,
    iv_weight: float = 1.0,
    imagined_weight: float = 1.0,
    iv_res: bool = True,
    max_games: int = 0,
    rules: str | None = None,
) -> EntityDataset:
    """
    既存の svwb td selfplay JSONL から Entity Transformer 用データセットを構築する。
    'b'（場の詳細属性）がある場合はそれを優先し、手札・クレスト・スカラーは 'x'/'v' から展開する。
    """
    rules_check = RulesCheck(rules)
    vocab_len = len(vocab)
    vocab_to_id = {cid: i + 1 for i, cid in enumerate(vocab)}
    zone_idx = {z: i for i, z in enumerate(zones)}
    scalar_base = len(zones) * vocab_len

    z_my_hand = zone_idx.get("myHand", -1)
    z_my_hand_boost = zone_idx.get("myHandBoost", -1)
    z_my_board = zone_idx.get("myBoard", -1)
    z_my_crest = zone_idx.get("myCrest", -1)
    z_opp_board = zone_idx.get("oppBoard", -1)
    z_opp_crest = zone_idx.get("oppCrest", -1)
    z_opp_rev = zone_idx.get("oppHandRevealed", -1)
    z_my_deck = zone_idx.get("myDeck", -1)
    z_my_grave = zone_idx.get("myGrave", -1)
    z_opp_grave = zone_idx.get("oppGrave", -1)

    card_ids_list: list[np.ndarray] = []
    zone_ids_list: list[np.ndarray] = []
    dyn_list: list[np.ndarray] = []
    mask_list: list[np.ndarray] = []
    scalars_list: list[np.ndarray] = []
    s_list: list[float] = []
    next_list: list[int] = []
    outcome_list: list[float] = []
    explored_list: list[int] = []
    holdout_list: list[int] = []
    phase_list: list[int] = []
    anchor_list: list[int] = []
    weight_list: list[float] = []
    pol_type_list: list[np.ndarray] = []
    pol_src_list: list[np.ndarray] = []
    pol_dst_list: list[np.ndarray] = []
    pol_mask_list: list[np.ndarray] = []
    pol_target_list: list[int] = []
    n_policy_samples = 0
    sum_off_list: list[int] = [0]
    sum_idx_chunks: list[np.ndarray] = []
    sum_w_chunks: list[np.ndarray] = []
    sum_mask_list: list[np.ndarray] = []
    sum_nnz = 0
    oh_ids_list: list[np.ndarray] = []
    oh_has_list: list[int] = []
    n_belief_samples = 0
    checks: list[tuple[int, float, list[float] | None]] = []

    n_games = 0
    n_iv_pairs = 0

    for path in files:
        with open(path, "r", encoding="utf-8") as f:
            for line in f:
                if max_games > 0 and n_games >= max_games:
                    break
                line = line.strip()
                if not line:
                    continue
                r = json.loads(line)
                rules_check(r, path)
                if "cmp" in r:
                    continue
                iv = r.get("iv")
                if iv is not None:
                    if iv_weight == 0.0:
                        continue
                    zone = iv.get("zone", "hand")
                    if zone in RES_ZONES and not iv_res:
                        continue
                    n_iv_pairs += 1

                n_games += 1
                is_hold = 1 if is_holdout_game(int(r["g"]), holdout) else 0
                winner = int(r["winner"])
                base_w = iv_weight if iv is not None else 1.0

                # "pol"（自己対戦の --policy 2）: ターンの途中の手の局面。席ごとに "samples" の後ろに並べる
                pol_seqs = r.get("pol") or [[], []]
                for p, seq in enumerate(r["samples"]):
                    prev = -1
                    for x, pol_only in [(x, False) for x in seq] + [(x, True) for x in pol_seqs[p]]:
                        ph = PHASE_POLICY_ONLY if pol_only else int(x["ph"])
                        if ph == 2 and (imagined_weight == 0.0 or prev < 0):
                            continue
                        i_sample = len(s_list)

                        c_ids = np.zeros(MAX_TOKENS, dtype=np.int16)
                        z_ids = np.zeros(MAX_TOKENS, dtype=np.uint8)
                        d_feat = np.zeros((MAX_TOKENS, ENTITY_DYN_DIM), dtype=np.float16)
                        t_mask = np.zeros(MAX_TOKENS, dtype=np.uint8)
                        sc = np.zeros(n_scalars, dtype=np.float32)

                        # トークン 0 = Global
                        z_ids[0] = ZONE_GLOBAL
                        t_mask[0] = 1
                        pos = 1

                        has_board_detail = "b" in x and x["b"] is not None
                        # "h"（実際の手札の並び）があれば手札トークンはそれから作る（推論・Policy の指し先と同じ並び）
                        has_hand_detail = "h" in x and x["h"] is not None
                        hand_boosts: dict[int, float] = {}
                        xs = x["x"]
                        vs = x["v"]

                        # 先にブースト値とスカラー、および 17 ゾーンサマリー（山札・墓地）を回収
                        sum_buckets: list[list[tuple[int, float]]] = [[], [], []]
                        for idx_raw, val_raw in zip(xs, vs):
                            if idx_raw >= scalar_base:
                                si = idx_raw - scalar_base
                                if si < n_scalars:
                                    sc[si] = float(val_raw)
                            else:
                                z_i = idx_raw // vocab_len
                                k_i = idx_raw % vocab_len
                                if z_i == z_my_hand_boost:
                                    hand_boosts[k_i] = float(val_raw)
                                elif z_i == z_my_deck:
                                    sum_buckets[0].append((k_i + 1, float(val_raw)))
                                elif z_i == z_my_grave:
                                    sum_buckets[1].append((k_i + 1, float(val_raw)))
                                elif z_i == z_opp_grave:
                                    sum_buckets[2].append((k_i + 1, float(val_raw)))

                        sm = np.zeros(NUM_SUMMARY_TOKENS, dtype=np.uint8)
                        for bi, bucket in enumerate(sum_buckets):
                            if bucket:
                                sm[bi] = 1
                                b_ids = np.asarray([k for k, _ in bucket], dtype=np.int64)
                                b_ws = np.asarray([w for _, w in bucket], dtype=np.float32)
                                b_ws /= max(float(b_ws.sum()), 1e-6)
                                sum_idx_chunks.append(b_ids)
                                sum_w_chunks.append(b_ws)
                                sum_nnz += len(bucket)
                            sum_off_list.append(sum_nnz)
                        sum_mask_list.append(sm)

                        # 盤面詳細 'b' がある場合は個別カードとして投入
                        if has_board_detail:
                            for side_idx, side_zone in ((0, ZONE_MY_BOARD), (1, ZONE_OPP_BOARD)):
                                for bc in x["b"][side_idx]:
                                    if pos >= MAX_TOKENS:
                                        break
                                    c_ids[pos] = vocab_to_id.get(str(bc.get("c", "")), 0)
                                    z_ids[pos] = side_zone
                                    tmp = np.zeros(ENTITY_DYN_DIM, dtype=np.float32)
                                    _fill_board_card_dyn(tmp, bc)
                                    d_feat[pos] = tmp.astype(np.float16)
                                    t_mask[pos] = 1
                                    pos += 1

                        # 手札を実際の並びで投入（語彙に無いカードも PAD=0 のトークンにする。entitynet.rs と同じ）
                        if has_hand_detail:
                            for hc in x["h"]:
                                if pos >= MAX_TOKENS:
                                    break
                                c_ids[pos] = vocab_to_id.get(str(hc.get("c", "")), 0)
                                z_ids[pos] = ZONE_MY_HAND
                                boost = min(float(hc.get("bo", 0)), 10.0) / 5.0
                                if boost != 0.0:
                                    d_feat[pos, 6] = np.float16(boost)
                                # td.rs の write_hand（2026-12-11 に足した項目。entitynet.rs の手札トークンと同じ値）
                                d_feat[pos, 21] = np.float16(1.0 if hc.get("ll") else 0.0)
                                d_feat[pos, 27] = np.float16(float(hc.get("cm", 0)) / 5.0)
                                d_feat[pos, 28] = np.float16(float(hc.get("am", 0)) / 5.0)
                                d_feat[pos, 29] = np.float16(float(hc.get("dm", 0)) / 5.0)
                                d_feat[pos, 30] = np.float16(float(hc.get("gv", 0)) / 5.0)
                                t_mask[pos] = 1
                                pos += 1

                        # 手札（'h'が無い場合）・クレスト・公開手札（＋'b'が無い場合の盤面）を投入
                        for idx_raw, val_raw in zip(xs, vs):
                            if idx_raw >= scalar_base or pos >= MAX_TOKENS:
                                continue
                            z_i = idx_raw // vocab_len
                            k_i = idx_raw % vocab_len
                            cnt = max(1, int(round(float(val_raw))))
                            tok_zone = 0
                            if z_i == z_my_hand and not has_hand_detail:
                                tok_zone = ZONE_MY_HAND
                            elif z_i == z_my_crest:
                                tok_zone = ZONE_MY_CREST
                            elif z_i == z_opp_crest:
                                tok_zone = ZONE_OPP_CREST
                            elif z_i == z_opp_rev:
                                tok_zone = ZONE_OPP_REVEALED
                            elif not has_board_detail and z_i == z_my_board:
                                tok_zone = ZONE_MY_BOARD
                            elif not has_board_detail and z_i == z_opp_board:
                                tok_zone = ZONE_OPP_BOARD
                            if tok_zone == 0:
                                continue
                            boost_v = hand_boosts.get(k_i, 0.0) / cnt if tok_zone == ZONE_MY_HAND else 0.0
                            for _ in range(cnt):
                                if pos >= MAX_TOKENS:
                                    break
                                c_ids[pos] = k_i + 1
                                z_ids[pos] = tok_zone
                                if boost_v != 0.0:
                                    d_feat[pos, 6] = np.float16(boost_v)
                                t_mask[pos] = 1
                                pos += 1

                        card_ids_list.append(c_ids)
                        zone_ids_list.append(z_ids)
                        dyn_list.append(d_feat)
                        mask_list.append(t_mask)
                        scalars_list.append(sc)
                        s_list.append(float(x["s"]))
                        next_list.append(-1)
                        outcome_list.append(1.0 if winner == p else 0.0)
                        explored_list.append(1 if x.get("ex") else 0)
                        holdout_list.append(is_hold)
                        phase_list.append(ph)
                        pt = np.zeros(MAX_POLICY_ACTIONS, dtype=np.uint8)
                        ps = np.zeros(MAX_POLICY_ACTIONS, dtype=np.uint8)
                        pd = np.zeros(MAX_POLICY_ACTIONS, dtype=np.uint8)
                        pm = np.zeros(MAX_POLICY_ACTIONS, dtype=np.uint8)
                        p_tgt = -1
                        pol = x.get("p")
                        # 指し先は実際の場・手札の並びの位置なので、"b" と "h" が無い局面（並びが揃わない）では Policy を学ばない
                        if isinstance(pol, dict) and has_board_detail and has_hand_detail:
                            acts = pol.get("a") or []
                            ci = int(pol.get("c", -1))
                            if 0 <= ci < len(acts) and ci < MAX_POLICY_ACTIONS and len(acts) >= 2:
                                lim = min(len(acts), MAX_POLICY_ACTIONS)
                                for ai in range(lim):
                                    t_a, s_a, d_a = acts[ai]
                                    pt[ai] = min(int(t_a), NUM_ACTION_TYPES - 1)
                                    ps[ai] = min(int(s_a), MAX_TOKENS - 1)
                                    pd[ai] = min(int(d_a), MAX_TOKENS - 1)
                                    pm[ai] = 1
                                p_tgt = ci
                                n_policy_samples += 1
                        pol_type_list.append(pt)
                        pol_src_list.append(ps)
                        pol_dst_list.append(pd)
                        pol_mask_list.append(pm)
                        pol_target_list.append(p_tgt)
                        oh_arr = np.full(MAX_BELIEF_CARDS, -1, dtype=np.int16)
                        oh = x.get("oh")
                        if isinstance(oh, list):
                            for oi, k_oh in enumerate(oh[:MAX_BELIEF_CARDS]):
                                k_int = int(k_oh)
                                if 0 <= k_int < vocab_len:
                                    oh_arr[oi] = k_int
                            oh_has_list.append(1)
                            n_belief_samples += 1
                        else:
                            oh_has_list.append(0)
                        oh_ids_list.append(oh_arr)
                        if "ze" in x:
                            checks.append((i_sample, float(x["ze"]), x.get("zp") if p_tgt >= 0 else None))
                        if pol_only:
                            anchor_list.append(-1)
                            weight_list.append(0.0)
                        elif ph == 2:
                            anchor_list.append(prev)
                            weight_list.append(base_w * imagined_weight)
                        else:
                            anchor_list.append(-1)
                            weight_list.append(base_w)
                            if prev >= 0:
                                next_list[prev] = i_sample
                            prev = i_sample

    check_idx = check_z = check_p = None
    if checks:
        check_idx = np.asarray([i for i, _, _ in checks], dtype=np.int64)
        check_z = np.asarray([z for _, z, _ in checks], dtype=np.float32)
        check_p = np.full((len(checks), MAX_POLICY_ACTIONS), np.nan, dtype=np.float32)
        for k, (_, _, zp) in enumerate(checks):
            if zp:
                lim = min(len(zp), MAX_POLICY_ACTIONS)
                check_p[k, :lim] = np.asarray(zp[:lim], dtype=np.float32)

    return EntityDataset(
        card_ids=np.stack(card_ids_list) if card_ids_list else np.zeros((0, MAX_TOKENS), dtype=np.int16),
        zone_ids=np.stack(zone_ids_list) if zone_ids_list else np.zeros((0, MAX_TOKENS), dtype=np.uint8),
        dyn_feat=np.stack(dyn_list) if dyn_list else np.zeros((0, MAX_TOKENS, ENTITY_DYN_DIM), dtype=np.float16),
        token_mask=np.stack(mask_list) if mask_list else np.zeros((0, MAX_TOKENS), dtype=np.uint8),
        scalars=np.stack(scalars_list) if scalars_list else np.zeros((0, n_scalars), dtype=np.float32),
        s=np.asarray(s_list, dtype=np.float32),
        next_idx=np.asarray(next_list, dtype=np.int32),
        outcome=np.asarray(outcome_list, dtype=np.float32),
        explored=np.asarray(explored_list, dtype=np.uint8),
        holdout=np.asarray(holdout_list, dtype=np.uint8),
        phase=np.asarray(phase_list, dtype=np.uint8),
        anchor=np.asarray(anchor_list, dtype=np.int32),
        weight=np.asarray(weight_list, dtype=np.float32),
        pol_type=np.stack(pol_type_list) if pol_type_list else np.zeros((0, MAX_POLICY_ACTIONS), dtype=np.uint8),
        pol_src=np.stack(pol_src_list) if pol_src_list else np.zeros((0, MAX_POLICY_ACTIONS), dtype=np.uint8),
        pol_dst=np.stack(pol_dst_list) if pol_dst_list else np.zeros((0, MAX_POLICY_ACTIONS), dtype=np.uint8),
        pol_mask=np.stack(pol_mask_list) if pol_mask_list else np.zeros((0, MAX_POLICY_ACTIONS), dtype=np.uint8),
        pol_target=np.asarray(pol_target_list, dtype=np.int16),
        n_policy_samples=n_policy_samples,
        sum_off=np.asarray(sum_off_list, dtype=np.int64),
        sum_idx=np.concatenate(sum_idx_chunks) if sum_idx_chunks else np.zeros(0, dtype=np.int64),
        sum_w=np.concatenate(sum_w_chunks) if sum_w_chunks else np.zeros(0, dtype=np.float32),
        sum_mask=np.stack(sum_mask_list) if sum_mask_list else np.zeros((0, NUM_SUMMARY_TOKENS), dtype=np.uint8),
        oh_ids=np.stack(oh_ids_list) if oh_ids_list else np.full((0, MAX_BELIEF_CARDS), -1, dtype=np.int16),
        oh_has=np.asarray(oh_has_list, dtype=np.uint8),
        n_belief_samples=n_belief_samples,
        n_games=n_games,
        n_iv_pairs=n_iv_pairs,
        rules=rules_check.fingerprint(),
        check_idx=check_idx,
        check_z=check_z,
        check_p=check_p,
    )


def gather_summary_batch(
    d: EntityDataset,
    ids: np.ndarray,
    device: torch.device,
) -> tuple[torch.Tensor, torch.Tensor, torch.Tensor, torch.Tensor]:
    """ids に対応する 3*len(ids) 個の 17 ゾーンサマリーバケットを CSR から切り出す。"""
    b = len(ids)
    bag_ids = (ids[:, None] * NUM_SUMMARY_TOKENS + np.arange(NUM_SUMMARY_TOKENS)[None, :]).reshape(-1)
    starts = d.sum_off[bag_ids]
    ends = d.sum_off[bag_ids + 1]
    lens = ends - starts
    total = int(lens.sum())
    if total == 0:
        idx_t = torch.zeros(0, dtype=torch.long, device=device)
        w_t = torch.zeros(0, dtype=torch.float32, device=device)
        off_t = torch.zeros(b * NUM_SUMMARY_TOKENS, dtype=torch.long, device=device)
    else:
        offsets_np = np.empty(len(bag_ids), dtype=np.int64)
        offsets_np[0] = 0
        if len(bag_ids) > 1:
            np.cumsum(lens[:-1], out=offsets_np[1:])
        pos = np.repeat(starts - offsets_np, lens) + np.arange(total, dtype=np.int64)
        idx_t = torch.from_numpy(d.sum_idx[pos]).to(device, non_blocking=True)
        w_t = torch.from_numpy(d.sum_w[pos]).to(device, non_blocking=True)
        off_t = torch.from_numpy(offsets_np).to(device, non_blocking=True)
    sm_t = torch.from_numpy(d.sum_mask[ids]).to(device, dtype=torch.bool, non_blocking=True)
    return idx_t, w_t, off_t, sm_t


@torch.no_grad()
def predict_all_entity(
    model: nn.Module,
    d: EntityDataset,
    device: torch.device,
    batch_size: int = 2048,
    use_amp: bool = True,
    batcher: EntityBatcher | None = None,
) -> np.ndarray:
    model.eval()
    n = len(d.s)
    out = np.empty(n, dtype=np.float32)
    amp_enabled = use_amp and device.type == "cuda"
    if batcher is None:
        batcher = EntityBatcher(d, device, "off")
    for start in range(0, n, batch_size):
        end = min(n, start + batch_size)
        ids = np.arange(start, end)
        cid, zid, dyn, msk, sc, s, _ = batcher.take(ids)
        s_idx, s_w, s_off, s_msk = gather_summary_batch(d, ids, device)
        with torch.amp.autocast("cuda", dtype=torch.bfloat16, enabled=amp_enabled):
            s_vecs = model.compute_summary_vecs(s_idx, s_w, s_off, end - start)
            probs = torch.sigmoid(model(cid, zid, dyn, msk, sc, s, s_vecs, s_msk))
        out[start:end] = probs.float().cpu().numpy()
    return out


@torch.no_grad()
def policy_holdout(
    model: nn.Module,
    d: EntityDataset,
    device: torch.device,
    batcher: EntityBatcher,
    batch_size: int = 2048,
) -> tuple[float, float, int]:
    """確かめ用の試合の、Policy の教師がある局面（ランダムに打った局面は除く）での交差エントロピー・1 位の一致率・局面の数"""
    model.eval()
    idx = np.nonzero((d.holdout == 1) & (d.explored == 0) & (d.pol_target >= 0))[0]
    loss_sum = 0.0
    correct = 0
    for start in range(0, len(idx), batch_size):
        ids = idx[start : start + batch_size]
        cid, zid, dyn, msk, sc, _, _ = batcher.take(ids)
        s_idx, s_w, s_off, s_msk = gather_summary_batch(d, ids, device)
        s_vecs = model.compute_summary_vecs(s_idx, s_w, s_off, len(ids))
        h = model.encode_tokens(cid, zid, dyn, msk, sc, s_vecs, s_msk)
        pt = torch.from_numpy(d.pol_type[ids]).to(device, dtype=torch.long)
        ps = torch.from_numpy(d.pol_src[ids]).to(device, dtype=torch.long)
        pd = torch.from_numpy(d.pol_dst[ids]).to(device, dtype=torch.long)
        pm = torch.from_numpy(d.pol_mask[ids]).to(device, dtype=torch.bool)
        tgt = torch.from_numpy(d.pol_target[ids]).to(device, dtype=torch.long)
        logits = model.policy_head(h, pt, ps, pd).float().masked_fill(~pm, -1e4)
        loss_sum += float(F.cross_entropy(logits, tgt, reduction="sum").item())
        correct += int((logits.argmax(dim=-1) == tgt).sum().item())
    n = len(idx)
    return (loss_sum / n, correct / n, n) if n > 0 else (0.0, 0.0, 0)


def run_self_test(device: torch.device) -> int:
    """EntityTransformerNet ＋ PointerPolicyHead の形状・勾配・推論スループットを検証する。"""
    torch.manual_seed(0)
    b, l, a = 128, MAX_TOKENS, 24
    net = EntityTransformerNet(
        vocab_size=900,
        n_scalars=42,
        d_model=128,
        n_heads=4,
        n_layers=2,
    ).to(device)
    n_params = sum(p.numel() for p in net.parameters())

    cid = torch.randint(0, 901, (b, l), device=device)
    zid = torch.randint(1, NUM_TOKEN_ZONES, (b, l), device=device)
    dyn = torch.randn(b, l, ENTITY_DYN_DIM, device=device)
    msk = torch.ones(b, l, dtype=torch.bool, device=device)
    msk[:, 22:] = False
    sc = torch.randn(b, 42, device=device)
    s = torch.randn(b, device=device)
    a_type = torch.randint(0, NUM_ACTION_TYPES, (b, a), device=device)
    src_i = torch.randint(0, 22, (b, a), device=device)
    dst_i = torch.randint(0, 22, (b, a), device=device)

    amp_enabled = device.type == "cuda"
    with torch.amp.autocast("cuda", dtype=torch.bfloat16, enabled=amp_enabled):
        h = net.encode_tokens(cid, zid, dyn, msk, sc)
        v_logit = net.value_from_hidden(h, msk, s)
        p_logit = net.policy_head(h, a_type, src_i, dst_i)
        b_logit = net.belief_from_hidden(h)
        loss = (
            v_logit.square().mean()
            + F.cross_entropy(p_logit, torch.zeros(b, dtype=torch.long, device=device))
            + F.binary_cross_entropy_with_logits(b_logit, torch.zeros_like(b_logit))
        )
    loss.backward()

    assert v_logit.shape == (b,), f"unexpected v_logit shape: {v_logit.shape}"
    assert p_logit.shape == (b, a), f"unexpected p_logit shape: {p_logit.shape}"
    assert all(p.grad is not None for p in net.parameters() if p.requires_grad), "missing grad"

    # バッチ推論スループット計測（128 局面 × 50 回）
    net.eval()
    if device.type == "cuda":
        torch.cuda.synchronize()
    t0 = time.perf_counter()
    with torch.no_grad(), torch.amp.autocast("cuda", dtype=torch.bfloat16, enabled=amp_enabled):
        for _ in range(50):
            net.forward_with_policy(cid, zid, dyn, msk, sc, s, a_type, src_i, dst_i)
    if device.type == "cuda":
        torch.cuda.synchronize()
    dt = time.perf_counter() - t0
    ms_per_batch = (dt / 50.0) * 1000.0
    pos_per_sec = (b * 50) / dt
    print(
        f"self-test OK: params={n_params:,}, device={device}, "
        f"batch({b})={ms_per_batch:.2f} ms ({pos_per_sec:,.0f} pos/s)",
        flush=True,
    )
    return 0


def parse_args() -> argparse.Namespace:
    p = argparse.ArgumentParser(description="Entity Transformer ＋ Pointer Policy Head トレーナー")
    p.add_argument("--self-test", action="store_true", help="モデル形状・勾配・推論スループットの単体検証のみ実行")
    p.add_argument("--model", default=None, help="vocab/zones/scalars 参照元の既存モデル (.json / .vnbin)")
    p.add_argument("--cards", default=None, help="静的カード属性用の data/cards.json")
    p.add_argument("--data", default=None, help="自己対戦 JSONL（カンマ区切りまたは glob）")
    p.add_argument("--rules", default=None, help="自己対戦の記録のルールの指紋がこれと一致することを確かめる（svwb golden rules）")
    p.add_argument("--cache", default=None, help="読み込んだデータセットのキャッシュ (.npz) のパス（JSONL の読み直しを省く）")
    p.add_argument("--gpu-resident", choices=["auto", "on", "off"], default="auto", help="局面の配列を GPU VRAM に常駐させるか")
    p.add_argument("--out", default=None, help="学習済みチェックポイント出力 (.pt)")
    p.add_argument("--out-etbin", default=None, help="Rust ネイティブ推論用バイナリ出力 (.etbin)")
    p.add_argument("--bin-dtype", choices=["f16", "f32"], default="f16", help=".etbin 出力精度")
    p.add_argument("--export-onnx", default=None, help="Value 推論用 ONNX 出力パス")
    p.add_argument("--d-model", type=int, default=128)
    p.add_argument("--n-heads", type=int, default=4)
    p.add_argument("--n-layers", type=int, default=2)
    p.add_argument("--epochs", type=int, default=6)
    p.add_argument("--batch", type=int, default=1024)
    p.add_argument("--lr", type=float, default=1e-3)
    p.add_argument("--l2", type=float, default=1e-4)
    p.add_argument("--lambda", dest="lam", type=float, default=0.7)
    p.add_argument("--policy-weight", type=float, default=0.5, help="Pointer Policy 損失の重み（--policy 1 データがあるとき有効）")
    p.add_argument("--belief-weight", type=float, default=0.3, help="Opponent Belief 補助損失の重み（--belief 1 データがあるとき有効）")
    p.add_argument("--holdout", type=float, default=0.1)
    p.add_argument(
        "--best-on",
        choices=["value", "policy"],
        default="value",
        help="残すエポックの選び方: value は確かめ用の勝敗の交差エントロピー、policy は確かめ用の Policy の交差エントロピー（Policy だけで打つモデル用）",
    )
    p.add_argument("--max-games", type=int, default=0, help="検証用に読み込む試合数の上限（0 = 全件）")
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--device", choices=["auto", "cpu", "cuda"], default="auto")
    p.add_argument("--no-amp", action="store_true", help="CUDA の bfloat16 AMP を無効にする")
    return p.parse_args()


def main() -> int:
    args = parse_args()
    device = (
        torch.device("cuda" if torch.cuda.is_available() else "cpu")
        if args.device == "auto"
        else torch.device(args.device)
    )
    if args.self_test:
        return run_self_test(device)

    if not args.model or not args.data:
        raise ValueError("--model と --data が必要です（単体テストは --self-test）")

    t0 = time.perf_counter()
    torch.manual_seed(args.seed)
    rng = np.random.default_rng(args.seed)

    raw_model = load_model_file(args.model)
    vocab = raw_model["vocab"]
    zones = raw_model["zones"]
    n_scalars = len(raw_model["scalars"])
    static_table = build_static_card_table(vocab, args.cards)

    files = expand_data_files(args.data)
    d: EntityDataset | None = None
    fp = (
        entity_cache_fingerprint(
            files,
            {
                "vocab": vocab,
                "zones": zones,
                "n_scalars": n_scalars,
                "holdout": args.holdout,
                "max_games": args.max_games,
            },
        )
        if args.cache
        else None
    )
    if args.cache and fp is not None:
        d = load_entity_cache(args.cache, fp)
        # ルールの指紋が --rules と違うキャッシュは使わず、記録から読み直して確かめる
        if d is not None and args.rules is not None and d.rules != args.rules:
            d = None
        if d is not None:
            print(f"キャッシュを読みました: {args.cache}", flush=True)
    if d is None:
        d = load_entity_data(
            files=files,
            vocab=vocab,
            zones=zones,
            n_scalars=n_scalars,
            holdout=args.holdout,
            max_games=args.max_games,
            rules=args.rules,
        )
        if args.cache and fp is not None:
            save_entity_cache(args.cache, d, fp)
            print(f"キャッシュを書き出しました: {args.cache}", flush=True)
    print(
        f"読み込み完了: 局面 {len(d.s)}（試合 {d.n_games}、確かめ用 {int(d.holdout.sum())}、"
        f"Policy付き {d.n_policy_samples}、Belief付き {d.n_belief_samples}） [{time.perf_counter() - t0:.1f}s]",
        flush=True,
    )

    net = EntityTransformerNet(
        vocab_size=len(vocab),
        n_scalars=n_scalars,
        d_model=args.d_model,
        n_heads=args.n_heads,
        n_layers=args.n_layers,
        static_card_table=static_table,
        init_a=float(raw_model.get("a", 0.05)),
        init_c=float(raw_model.get("c", 0.0)),
    ).to(device)
    use_amp = (not args.no_amp) and (device.type == "cuda")
    print(
        f"EntityTransformerNet: params={sum(p.numel() for p in net.parameters()):,}, "
        f"d={args.d_model}, heads={args.n_heads}, layers={args.n_layers}, amp={use_amp}",
        flush=True,
    )

    optimizer = torch.optim.AdamW(net.parameters(), lr=args.lr, weight_decay=args.l2)
    train_idx = np.nonzero((d.holdout == 0) & (d.explored == 0))[0]
    n_train_val = int((d.phase[train_idx] != PHASE_POLICY_ONLY).sum())
    steps_per_epoch = max(1, (len(train_idx) + args.batch - 1) // args.batch)
    scheduler = torch.optim.lr_scheduler.CosineAnnealingLR(
        optimizer, T_max=steps_per_epoch * args.epochs, eta_min=0.0
    )

    batcher = EntityBatcher(d, device, args.gpu_resident)

    # 予測（TD 目標・確かめ用の損失のもと）は bf16 にしない（精度が 3 桁ほどに落ちる）。AMP は学習の順伝播・逆伝播だけ
    v0 = predict_all_entity(net, d, device, use_amp=False, batcher=batcher)
    # エポック末の予測と TD 目標は、そのまま次のエポックの目標に使う（重みが同じなので作り直さない）
    targets = lambda_returns(d, v0, args.lam)
    report("学習前", d, v0, targets)
    by_policy = args.best_on == "policy"
    if by_policy and d.n_policy_samples == 0:
        raise ValueError("--best-on policy には Policy の教師のある記録（td selfplay --policy 1 か 2）が要ります")
    best_loss = policy_holdout(net, d, device, batcher)[0] if by_policy else holdout_loss(d, v0, {0, 2})
    best_state = {k: v.detach().cpu().clone() for k, v in net.state_dict().items()}
    best_epoch = 0

    for epoch in range(args.epochs):
        ep_t0 = time.perf_counter()
        perm = rng.permutation(train_idx)

        net.train()
        # 損失・正解数は GPU 上で足し、エポック末に 1 回だけ取り出す（ミニバッチごとの .item() で GPU を待たないため）
        loss_sum_t = torch.zeros((), dtype=torch.float64, device=device)
        pol_loss_sum_t = torch.zeros((), dtype=torch.float64, device=device)
        pol_correct_t = torch.zeros((), dtype=torch.int64, device=device)
        pol_count = 0
        bel_loss_sum_t = torch.zeros((), dtype=torch.float64, device=device)
        bel_count = 0
        use_policy = d.n_policy_samples > 0 and args.policy_weight > 0.0
        use_belief = d.n_belief_samples > 0 and args.belief_weight > 0.0
        for b0 in range(0, len(perm), args.batch):
            ids = perm[b0 : b0 + args.batch]
            cid, zid, dyn, msk, sc, s, w = batcher.take(ids)
            tgt = torch.from_numpy(targets[ids]).to(device, non_blocking=True)
            s_idx, s_w, s_off, s_msk = gather_summary_batch(d, ids, device)

            optimizer.zero_grad(set_to_none=True)
            with torch.amp.autocast("cuda", dtype=torch.bfloat16, enabled=use_amp):
                s_vecs = net.compute_summary_vecs(s_idx, s_w, s_off, len(ids))
                h = net.encode_tokens(cid, zid, dyn, msk, sc, s_vecs, s_msk)
                full_msk = torch.cat([msk, s_msk], dim=1)
                logits = net.value_from_hidden(h, full_msk, s)
                bce = F.binary_cross_entropy_with_logits(logits, tgt, reduction="none")
                # Policy だけを学ぶ局面（重み 0）は勝敗の損失の平均に数えない（混ぜても勝敗の勾配の大きさが変わらないよう）
                is_val = d.phase[ids] != PHASE_POLICY_ONLY
                n_val = int(is_val.sum())
                if n_val == len(ids):
                    loss = (w * bce).mean()
                    bce_val = bce
                else:
                    loss = (w * bce).sum() / max(1, n_val)
                    bce_val = bce[torch.from_numpy(is_val).to(device)]

                if use_policy:
                    pt_np = d.pol_target[ids]
                    has_pol = pt_np >= 0
                    if np.any(has_pol):
                        pt_t = torch.from_numpy(d.pol_type[ids]).to(device, dtype=torch.long, non_blocking=True)
                        ps_t = torch.from_numpy(d.pol_src[ids]).to(device, dtype=torch.long, non_blocking=True)
                        pd_t = torch.from_numpy(d.pol_dst[ids]).to(device, dtype=torch.long, non_blocking=True)
                        pm_t = torch.from_numpy(d.pol_mask[ids]).to(device, dtype=torch.bool, non_blocking=True)
                        p_logits = net.policy_head(h, pt_t, ps_t, pd_t).masked_fill(~pm_t, -1e4)
                        has_pol_t = torch.from_numpy(has_pol).to(device)
                        p_tgt_t = torch.from_numpy(pt_np[has_pol]).to(device, dtype=torch.long)
                        p_sel = p_logits[has_pol_t]
                        p_loss = F.cross_entropy(p_sel, p_tgt_t)
                        loss = loss + args.policy_weight * p_loss
                        n_pol = int(has_pol.sum())
                        pol_loss_sum_t += p_loss.detach().double() * n_pol
                        pol_correct_t += (p_sel.detach().argmax(dim=-1) == p_tgt_t).sum()
                        pol_count += n_pol

                if use_belief:
                    has_bel = d.oh_has[ids] != 0
                    if np.any(has_bel):
                        bel_rows = np.nonzero(has_bel)[0]
                        bel_rows_t = torch.from_numpy(bel_rows).to(device, dtype=torch.long)
                        b_logits = net.belief_from_hidden(h.index_select(0, bel_rows_t))
                        b_tgt = torch.zeros_like(b_logits)
                        oh_sub = d.oh_ids[ids[bel_rows]]
                        rr, cc = np.nonzero(oh_sub >= 0)
                        if len(rr) > 0:
                            b_tgt[
                                torch.from_numpy(rr).to(device, dtype=torch.long),
                                torch.from_numpy(oh_sub[rr, cc]).to(device, dtype=torch.long),
                            ] = 1.0
                        # 陽性（相手手札カード数 ~5 / vocab ~900）の希薄さを pos_weight=20 で補正
                        pos_w = torch.tensor(20.0, device=device, dtype=b_logits.dtype)
                        b_loss = F.binary_cross_entropy_with_logits(b_logits, b_tgt, pos_weight=pos_w)
                        loss = loss + args.belief_weight * b_loss
                        bel_loss_sum_t += b_loss.detach().double() * len(bel_rows)
                        bel_count += len(bel_rows)
            loss.backward()
            torch.nn.utils.clip_grad_norm_(net.parameters(), 1.0)
            optimizer.step()
            scheduler.step()
            with torch.no_grad():
                net.a.clamp_(min=0.005)
            loss_sum_t += bce_val.detach().sum(dtype=torch.float64)

        v_ep = predict_all_entity(net, d, device, use_amp=False, batcher=batcher)
        targets = lambda_returns(d, v_ep, args.lam)
        ep_sec = time.perf_counter() - ep_t0
        cur_lr = optimizer.param_groups[0]["lr"]
        pol_loss_sum = float(pol_loss_sum_t.item())
        pol_correct = int(pol_correct_t.item())
        bel_loss_sum = float(bel_loss_sum_t.item())
        pol_str = (
            f"、Policy損失 {pol_loss_sum / pol_count:.3f} (top1 {100.0 * pol_correct / pol_count:.1f}%)"
            if pol_count > 0
            else ""
        )
        bel_str = f"、Belief損失 {bel_loss_sum / bel_count:.3f}" if bel_count > 0 else ""
        report(
            f"エポック {epoch + 1}（学習TD {loss_sum_t.item() / max(1, n_train_val):.4f}{pol_str}{bel_str}、"
            f"a {net.a.item():.4f}、c {net.c.item():.3f}、lr {cur_lr:.2e}、{ep_sec:.1f}s）",
            d,
            v_ep,
            targets,
        )
        if by_policy:
            hl, top1, n_hold = policy_holdout(net, d, device, batcher)
            print(f"  確かめ用の Policy({n_hold}) 交差エントロピー {hl:.4f} 1 位の一致 {100.0 * top1:.1f}%", flush=True)
        else:
            hl = holdout_loss(d, v_ep, {0, 2})
        if hl < best_loss:
            best_loss = hl
            best_epoch = epoch + 1
            best_state = {k: v.detach().cpu().clone() for k, v in net.state_dict().items()}

    net.load_state_dict(best_state)
    print(
        f"最良エポック: {best_epoch}（holdout {'Policy の' if by_policy else ''}交差エントロピー {best_loss:.4f}）",
        flush=True,
    )

    if args.out:
        out_dir = os.path.dirname(os.path.abspath(args.out))
        if out_dir:
            os.makedirs(out_dir, exist_ok=True)
        torch.save(
            {
                "state_dict": net.state_dict(),
                "vocab": vocab,
                "zones": zones,
                "scalars": raw_model["scalars"],
                "d_model": args.d_model,
                "n_heads": args.n_heads,
                "n_layers": args.n_layers,
            },
            args.out,
        )
        print(f"チェックポイントを書き出しました: {args.out}", flush=True)

    if args.out_etbin:
        save_etbin(
            args.out_etbin,
            net,
            vocab=vocab,
            zones=zones,
            scalars=raw_model["scalars"],
            base_weights=raw_model.get("baseWeights", {}),
            dtype=args.bin_dtype,
            include_policy=(d.n_policy_samples > 0 and args.policy_weight > 0.0),
        )
        sz_mb = os.path.getsize(args.out_etbin) / (1024 * 1024)
        print(f".etbin を書き出しました: {args.out_etbin} ({sz_mb:.2f} MB)", flush=True)

    if args.export_onnx:
        net_cpu = net.to("cpu").eval()
        dummy = (
            torch.zeros(1, MAX_TOKENS, dtype=torch.long),
            torch.ones(1, MAX_TOKENS, dtype=torch.long),
            torch.zeros(1, MAX_TOKENS, ENTITY_DYN_DIM, dtype=torch.float32),
            torch.ones(1, MAX_TOKENS, dtype=torch.bool),
            torch.zeros(1, n_scalars, dtype=torch.float32),
            torch.zeros(1, dtype=torch.float32),
        )
        torch.onnx.export(
            net_cpu,
            dummy,
            args.export_onnx,
            input_names=["card_ids", "zone_ids", "dyn_feat", "token_mask", "scalars", "s"],
            output_names=["value_logit"],
            dynamic_axes={
                "card_ids": {0: "batch"},
                "zone_ids": {0: "batch"},
                "dyn_feat": {0: "batch"},
                "token_mask": {0: "batch"},
                "scalars": {0: "batch"},
                "s": {0: "batch"},
                "value_logit": {0: "batch"},
            },
            opset_version=17,
        )
        print(f"ONNX を書き出しました: {args.export_onnx}", flush=True)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
