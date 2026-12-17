#!/usr/bin/env python3
"""
PyTorch (CUDA / CPU) 版 TD(λ) ValueNet トレーナー。

既存の scripts/td-main.ts (`npm run td -- train`) と入力データ (JSONL)・モデル形式 (JSON) を
完全互換に保ちつつ、RTX 5080 等の GPU で高速に学習できるようにする。

主な追加機能:
- EmbeddingBag による疎入力の高速 GPU 計算
- Cosine Annealing 学習率スケジュール (`--schedule cosine`)
- 指定デッキ特化ファインチューニング (`--focus-deck`, `--focus-weight`, `--focus-only`, `--anchor-l2`)
- CPU / CUDA 切り替え (`--device auto|cpu|cuda`)
"""

from __future__ import annotations

import argparse
import glob
import hashlib
import json
import math
import os
import struct
import sys
import time
from dataclasses import dataclass
from typing import Any

import numpy as np
import torch
import torch.nn as nn
import torch.nn.functional as F

PHASE_OF = {"end": 0, "after": 1, "imagined": 2}
RES_ZONES = {"res", "oppRes"}
VNBIN_MAGIC = b"SVWB_VN1"


def load_model_file(path: str) -> dict[str, Any]:
    """ValueNetModel を .json または .vnbin から読み込む。"""
    with open(path, "rb") as f:
        head = f.read(8)
        f.seek(0)
        if head != VNBIN_MAGIC:
            return json.loads(f.read().decode("utf-8"))
        data = f.read()

    if len(data) < 16:
        raise ValueError(f"{path}: VNBIN ヘッダが短すぎます")
    dtype_code = data[8]
    if dtype_code == 1:
        np_dtype = np.float32
        elem_size = 4
    elif dtype_code == 2:
        np_dtype = np.float16
        elem_size = 2
    else:
        raise ValueError(f"{path}: 未対応の dtype={dtype_code}")
    meta_len = struct.unpack_from("<I", data, 12)[0]
    meta = json.loads(data[16 : 16 + meta_len].decode("utf-8"))
    pos = 16 + meta_len

    def take(count: int) -> np.ndarray:
        nonlocal pos
        nbytes = count * elem_size
        arr = np.frombuffer(data, dtype=np_dtype, count=count, offset=pos).astype(np.float32)
        pos += nbytes
        return arr

    n_in = len(meta["zones"]) * len(meta["vocab"]) + len(meta["scalars"])
    hidden = int(meta["hidden"])
    w1 = take(n_in * hidden)
    b1 = take(hidden)
    layers = []
    prev = hidden
    for m in meta.get("layer_sizes", []):
        m = int(m)
        w = take(prev * m)
        b = take(m)
        layers.append({"w": w, "b": b})
        prev = m
    w2 = take(prev)
    if pos != len(data):
        raise ValueError(f"{path}: 末尾に余分なデータ ({len(data) - pos} bytes)")
    out: dict[str, Any] = {
        "kind": meta["kind"],
        "version": meta["version"],
        "vocab": meta["vocab"],
        "zones": meta["zones"],
        "scalars": meta["scalars"],
        "hidden": hidden,
        "w1": w1,
        "b1": b1,
        "w2": w2,
        "b2": meta["b2"],
        "a": meta["a"],
        "c": meta["c"],
        "baseWeights": meta.get("baseWeights", {}),
    }
    if layers:
        out["layers"] = layers
    return out


def save_vnbin(path: str, model: "SparseValueNet", dtype: str = "f16") -> None:
    """SparseValueNet を軽量バイナリ形式 (.vnbin) で保存する。"""
    if dtype == "f32":
        dtype_code = 1
        np_dtype = np.float32
    elif dtype == "f16":
        dtype_code = 2
        np_dtype = np.float16
    else:
        raise ValueError(f"未対応の bin-dtype: {dtype}")

    meta = {
        "kind": model.raw_meta["kind"],
        "version": model.raw_meta["version"],
        "vocab": model.raw_meta["vocab"],
        "zones": model.raw_meta["zones"],
        "scalars": model.raw_meta["scalars"],
        "hidden": model.hidden,
        "layer_sizes": [int(lin.out_features) for lin in model.layers],
        "b2": float(model.b2.item()),
        "a": float(model.a.item()),
        "c": float(model.c.item()),
        "baseWeights": model.raw_meta.get("baseWeights", {}),
    }
    meta_bytes = json.dumps(meta, separators=(",", ":")).encode("utf-8")
    header = VNBIN_MAGIC + bytes([dtype_code, 0, 0, 0]) + struct.pack("<I", len(meta_bytes))

    chunks: list[bytes] = [
        header,
        meta_bytes,
        model.w1.detach().cpu().numpy().astype(np_dtype, copy=False).tobytes(),
        model.b1.detach().cpu().numpy().astype(np_dtype, copy=False).tobytes(),
    ]
    for lin in model.layers:
        chunks.append(lin.weight.detach().t().contiguous().cpu().numpy().astype(np_dtype, copy=False).tobytes())
        chunks.append(lin.bias.detach().cpu().numpy().astype(np_dtype, copy=False).tobytes())
    chunks.append(model.w2.detach().cpu().numpy().astype(np_dtype, copy=False).tobytes())

    with open(path, "wb") as f:
        for ch in chunks:
            f.write(ch)


def is_holdout_game(g: int, holdout: float) -> bool:
    """scripts/td-main.ts と完全一致する holdout 判定。"""
    h = ((g * 2654435761) & 0xFFFFFFFF) % 1000
    return (h / 1000.0) < holdout


@dataclass
class Dataset:
    off: np.ndarray       # int64, len = N + 1
    idx: np.ndarray       # int64, len = nnz
    val: np.ndarray       # float32, len = nnz
    s: np.ndarray         # float32, len = N
    next_idx: np.ndarray  # int32, len = N
    outcome: np.ndarray   # float32, len = N
    explored: np.ndarray  # uint8, len = N
    holdout: np.ndarray   # uint8, len = N
    phase: np.ndarray     # uint8, len = N
    anchor: np.ndarray    # int32, len = N
    weight: np.ndarray    # float32, len = N
    n_games: int
    n_iv_pairs: int
    rules: str = "指紋なし"  # 記録のルールの指紋（RulesCheck が確かめた 1 種類。キャッシュにも保存する）


class RulesCheck:
    """自己対戦の記録のルールの指紋（各行の "rules"。`svwb golden rules`）が 1 種類だけかを確かめる。
    カードの能力・エンジンを直す前と後の記録を混ぜて学ばないため。expected を渡せばそれとも比べる"""

    def __init__(self, expected: str | None = None) -> None:
        self.expected = expected
        self.seen: set[str] = set()

    def __call__(self, r: dict, path: str) -> None:
        fp = r.get("rules", "指紋なし")  # 2026-12-12 より前の記録には無い
        if self.expected is not None and fp != self.expected:
            raise ValueError(f"{path} のルールの指紋は {fp} で、--rules {self.expected} と違います（ルールを直す前の自己対戦の記録）")
        self.seen.add(fp)
        if len(self.seen) > 1:
            raise ValueError(f"違うルールの自己対戦の記録が混ざっています: {', '.join(sorted(self.seen))}（{path}）")

    def fingerprint(self) -> str:
        """確かめた記録のルールの指紋（記録が無ければ "指紋なし"）"""
        return next(iter(self.seen), "指紋なし")


def check_dataset_rules(d: "Dataset", expected: str | None, src: str) -> None:
    """キャッシュから読んだデータも含め、記録のルールの指紋が --rules と一致するかを確かめる"""
    if expected is not None and d.rules != expected:
        raise ValueError(f"{src} のルールの指紋は {d.rules} で、--rules {expected} と違います（ルールを直す前の自己対戦の記録）")


def expand_data_files(spec: str) -> list[str]:
    files: list[str] = []
    for part in spec.split(","):
        part = part.strip()
        if not part:
            continue
        matched = sorted(glob.glob(part))
        if matched:
            files.extend(matched)
        else:
            files.append(part)
    if not files:
        raise ValueError(f"データファイルが見つかりません: {spec}")
    return files


def load_data(
    files: list[str],
    holdout: float,
    iv_weight: float = 1.0,
    imagined_weight: float = 1.0,
    iv_res: bool = True,
    focus_deck: str | None = None,
    focus_weight: float = 1.0,
    focus_only: bool = False,
    rules: str | None = None,
) -> Dataset:
    """svwb td selfplay が出力した JSONL を CSR 形式の NumPy 配列に読み込む。"""
    rules_check = RulesCheck(rules)
    off_list: list[int] = [0]
    idx_chunks: list[np.ndarray] = []
    val_chunks: list[np.ndarray] = []
    s_list: list[float] = []
    next_list: list[int] = []
    outcome_list: list[float] = []
    explored_list: list[int] = []
    holdout_list: list[int] = []
    phase_list: list[int] = []
    anchor_list: list[int] = []
    weight_list: list[float] = []

    n_games = 0
    n_iv_pairs = 0
    nnz = 0

    for path in files:
        with open(path, "r", encoding="utf-8") as f:
            for line in f:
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
                decks = r.get("decks", ["", ""])
                base_w = iv_weight if iv is not None else 1.0

                for p, seq in enumerate(r["samples"]):
                    deck_name = decks[p] if p < len(decks) else ""
                    is_focus = (focus_deck is not None) and (focus_deck in deck_name)
                    if focus_only and not is_focus:
                        continue
                    player_w = base_w * (focus_weight if is_focus else 1.0)

                    prev = -1
                    for x in seq:
                        ph = int(x["ph"])
                        if ph == 2 and (imagined_weight == 0.0 or prev < 0):
                            continue
                        i = len(s_list)
                        xs = x["x"]
                        vs = x["v"]
                        if xs:
                            idx_chunks.append(np.asarray(xs, dtype=np.int64))
                            val_chunks.append(np.asarray(vs, dtype=np.float32))
                            nnz += len(xs)
                        off_list.append(nnz)
                        s_list.append(float(x["s"]))
                        next_list.append(-1)
                        outcome_list.append(1.0 if winner == p else 0.0)
                        explored_list.append(1 if x.get("ex") else 0)
                        holdout_list.append(is_hold)
                        phase_list.append(ph)
                        if ph == 2:
                            anchor_list.append(prev)
                            weight_list.append(player_w * imagined_weight)
                        else:
                            anchor_list.append(-1)
                            weight_list.append(player_w)
                            if prev >= 0:
                                next_list[prev] = i
                            prev = i

    idx_arr = np.concatenate(idx_chunks) if idx_chunks else np.zeros(0, dtype=np.int64)
    val_arr = np.concatenate(val_chunks) if val_chunks else np.zeros(0, dtype=np.float32)

    return Dataset(
        off=np.asarray(off_list, dtype=np.int64),
        idx=idx_arr,
        val=val_arr,
        s=np.asarray(s_list, dtype=np.float32),
        next_idx=np.asarray(next_list, dtype=np.int32),
        outcome=np.asarray(outcome_list, dtype=np.float32),
        explored=np.asarray(explored_list, dtype=np.uint8),
        holdout=np.asarray(holdout_list, dtype=np.uint8),
        phase=np.asarray(phase_list, dtype=np.uint8),
        anchor=np.asarray(anchor_list, dtype=np.int32),
        weight=np.asarray(weight_list, dtype=np.float32),
        n_games=n_games,
        n_iv_pairs=n_iv_pairs,
        rules=rules_check.fingerprint(),
    )


def dataset_fingerprint(
    files: list[str],
    holdout: float,
    iv_weight: float,
    imagined_weight: float,
    iv_res: bool,
    focus_deck: str | None,
    focus_weight: float,
    focus_only: bool,
) -> str:
    """ソースファイル群と読み込み条件からキャッシュ検証用の指紋を作る。"""
    h = hashlib.sha256()
    meta = {
        "holdout": holdout,
        "iv_weight": iv_weight,
        "imagined_weight": imagined_weight,
        "iv_res": iv_res,
        "focus_deck": focus_deck,
        "focus_weight": focus_weight,
        "focus_only": focus_only,
        "files": [
            [os.path.abspath(p), os.path.getsize(p), int(os.path.getmtime(p))]
            for p in files
        ],
    }
    h.update(json.dumps(meta, sort_keys=True, separators=(",", ":")).encode("utf-8"))
    return h.hexdigest()


def save_dataset_cache(path: str, d: Dataset, fingerprint: str) -> None:
    """Dataset を非圧縮 .npz として高速に書き出す。"""
    out_dir = os.path.dirname(os.path.abspath(path))
    if out_dir:
        os.makedirs(out_dir, exist_ok=True)
    np.savez(
        path,
        off=d.off,
        idx=d.idx,
        val=d.val,
        s=d.s,
        next_idx=d.next_idx,
        outcome=d.outcome,
        explored=d.explored,
        holdout=d.holdout,
        phase=d.phase,
        anchor=d.anchor,
        weight=d.weight,
        meta=np.asarray([d.n_games, d.n_iv_pairs], dtype=np.int64),
        fingerprint=np.asarray([fingerprint]),
        rules=np.asarray([d.rules]),
    )


def load_dataset_cache(path: str, expected_fp: str | None = None) -> Dataset | None:
    """キャッシュ .npz を読み込む。指紋が一致しなければ None を返す。"""
    if not os.path.exists(path):
        return None
    try:
        z = np.load(path, allow_pickle=False)
        if expected_fp is not None:
            fp = str(z["fingerprint"][0]) if "fingerprint" in z else ""
            if fp != expected_fp:
                return None
        meta = z["meta"]
        return Dataset(
            off=np.array(z["off"], dtype=np.int64, copy=False),
            idx=np.array(z["idx"], dtype=np.int64, copy=False),
            val=np.array(z["val"], dtype=np.float32, copy=False),
            s=np.array(z["s"], dtype=np.float32, copy=False),
            next_idx=np.array(z["next_idx"], dtype=np.int32, copy=False),
            outcome=np.array(z["outcome"], dtype=np.float32, copy=False),
            explored=np.array(z["explored"], dtype=np.uint8, copy=False),
            holdout=np.array(z["holdout"], dtype=np.uint8, copy=False),
            phase=np.array(z["phase"], dtype=np.uint8, copy=False),
            anchor=np.array(z["anchor"], dtype=np.int32, copy=False),
            weight=np.array(z["weight"], dtype=np.float32, copy=False),
            n_games=int(meta[0]),
            n_iv_pairs=int(meta[1]),
            # ルールの指紋を保存する前のキャッシュには無い
            rules=str(z["rules"][0]) if "rules" in z else "指紋なし",
        )
    except Exception:
        return None


@dataclass
class GpuDataset:
    """学習・推論に使う CSR 配列を丸ごと GPU VRAM に常駐させた表現。"""
    off: torch.Tensor     # int64, len = N + 1
    idx: torch.Tensor     # int64, len = nnz
    val: torch.Tensor     # float32, len = nnz
    s: torch.Tensor       # float32, len = N
    weight: torch.Tensor  # float32, len = N


def try_make_gpu_dataset(d: Dataset, device: torch.device, mode: str) -> GpuDataset | None:
    if device.type != "cuda" or mode == "off":
        return None
    need_bytes = (
        d.off.nbytes + d.idx.nbytes + d.val.nbytes + d.s.nbytes + d.weight.nbytes
    )
    if mode == "auto":
        free_bytes, _ = torch.cuda.mem_get_info(device)
        # エポックごとの連続パック用に約 2 倍のバッファを見込む
        if need_bytes * 2 > int(free_bytes * 0.70):
            return None
    return GpuDataset(
        off=torch.from_numpy(d.off).to(device),
        idx=torch.from_numpy(d.idx).to(device),
        val=torch.from_numpy(d.val).to(device),
        s=torch.from_numpy(d.s).to(device),
        weight=torch.from_numpy(d.weight).to(device),
    )


def pack_epoch_gpu(
    dg: GpuDataset,
    perm_g: torch.Tensor,
    targets_g: torch.Tensor,
) -> tuple[torch.Tensor, torch.Tensor, torch.Tensor, np.ndarray, torch.Tensor, torch.Tensor, torch.Tensor]:
    """エポック開始時に 1 回だけ perm 順の連続 CSR 配列を GPU 上に構築する。"""
    starts = dg.off.index_select(0, perm_g)
    ends = dg.off.index_select(0, perm_g + 1)
    lens = ends - starts
    ep_off_g = torch.empty(lens.numel() + 1, dtype=torch.long, device=dg.off.device)
    ep_off_g[0] = 0
    torch.cumsum(lens, dim=0, out=ep_off_g[1:])
    base = torch.repeat_interleave(starts - ep_off_g[:-1], lens)
    total = base.numel()
    if total == 0:
        ep_idx = torch.empty(0, dtype=torch.long, device=dg.off.device)
        ep_val = torch.empty(0, dtype=torch.float32, device=dg.off.device)
    else:
        pos = base + torch.arange(total, dtype=torch.long, device=dg.off.device)
        ep_idx = dg.idx.index_select(0, pos)
        ep_val = dg.val.index_select(0, pos)
    ep_s = dg.s.index_select(0, perm_g)
    ep_tgt = targets_g.index_select(0, perm_g)
    ep_w = dg.weight.index_select(0, perm_g)
    ep_off_np = ep_off_g.cpu().numpy()
    return ep_idx, ep_val, ep_off_g, ep_off_np, ep_s, ep_tgt, ep_w


class SparseValueNet(nn.Module):
    """既存の ValueNetModel (JSON) と数式的に完全一致する PyTorch モデル。"""

    def __init__(self, raw: dict[str, Any], fit_a: bool = True) -> None:
        super().__init__()
        if raw.get("board"):
            raise ValueError("board ネットワーク付きモデルは現在 td_train_gpu.py では未対応です")
        self.raw_meta = {
            k: v
            for k, v in raw.items()
            if k not in ("w1", "b1", "layers", "w2", "b2", "a", "c", "attr")
        }
        vocab_len = len(raw["vocab"])
        n_in = len(raw["zones"]) * vocab_len + len(raw["scalars"])
        hidden = int(raw["hidden"])
        self.n_in = n_in
        self.hidden = hidden

        w1 = torch.tensor(raw["w1"], dtype=torch.float32).view(n_in, hidden)
        b1 = torch.tensor(raw["b1"], dtype=torch.float32).view(hidden)
        self.w1 = nn.Parameter(w1)
        self.b1 = nn.Parameter(b1)

        self.layers = nn.ModuleList()
        prev = hidden
        for l in raw.get("layers", []):
            m = len(l["b"])
            lin = nn.Linear(prev, m)
            # JSON の w は [in_dim, out_dim] の row-major。nn.Linear は [out_dim, in_dim]
            with torch.no_grad():
                lin.weight.copy_(torch.tensor(l["w"], dtype=torch.float32).view(prev, m).t())
                lin.bias.copy_(torch.tensor(l["b"], dtype=torch.float32).view(m))
            self.layers.append(lin)
            prev = m

        self.w2 = nn.Parameter(torch.tensor(raw["w2"], dtype=torch.float32).view(prev))
        self.b2 = nn.Parameter(torch.tensor(float(raw["b2"]), dtype=torch.float32))
        self.c = nn.Parameter(torch.tensor(float(raw["c"]), dtype=torch.float32))
        self.a = nn.Parameter(torch.tensor(float(raw["a"]), dtype=torch.float32), requires_grad=fit_a)

    def forward_nn(
        self,
        idx: torch.Tensor,
        val: torch.Tensor,
        offsets: torch.Tensor,
    ) -> torch.Tensor:
        h = F.embedding_bag(idx, self.w1, offsets=offsets, per_sample_weights=val, mode="sum")
        h = F.relu(h + self.b1)
        for lin in self.layers:
            h = F.relu(lin(h))
        return h @ self.w2 + self.b2

    def forward_logits(
        self,
        idx: torch.Tensor,
        val: torch.Tensor,
        offsets: torch.Tensor,
        s: torch.Tensor,
    ) -> torch.Tensor:
        z = self.forward_nn(idx, val, offsets)
        return self.a * s + self.c + z

    def forward(
        self,
        idx: torch.Tensor,
        val: torch.Tensor,
        offsets: torch.Tensor,
        s: torch.Tensor,
    ) -> torch.Tensor:
        return self.forward_logits(idx, val, offsets, s)

    def to_raw_dict(self, round_digits: int = 6) -> dict[str, Any]:
        """既存 ValueNetModel 互換の dict に書き出す。"""
        def fmt_arr(t: torch.Tensor) -> list[float]:
            arr = t.detach().cpu().numpy().reshape(-1).astype(np.float64)
            return np.round(arr, round_digits).tolist()

        out = dict(self.raw_meta)
        out["w1"] = fmt_arr(self.w1)
        out["b1"] = fmt_arr(self.b1)
        if len(self.layers) > 0:
            out["layers"] = [
                {
                    "w": fmt_arr(lin.weight.t().contiguous()),
                    "b": fmt_arr(lin.bias),
                }
                for lin in self.layers
            ]
        out["w2"] = fmt_arr(self.w2)
        out["b2"] = round(float(self.b2.item()), round_digits)
        out["c"] = round(float(self.c.item()), round_digits)
        out["a"] = round(float(self.a.item()), round_digits)
        return out


def gather_batch(
    d: Dataset,
    batch_indices: np.ndarray,
    device: torch.device,
) -> tuple[torch.Tensor, torch.Tensor, torch.Tensor, torch.Tensor]:
    """CSR 配列から任意のミニバッチ添字を切り出して GPU/CPU テンソルに変換する。"""
    starts = d.off[batch_indices]
    ends = d.off[batch_indices + 1]
    lens = ends - starts
    total = int(lens.sum())

    if total == 0:
        idx_t = torch.zeros(0, dtype=torch.long, device=device)
        val_t = torch.zeros(0, dtype=torch.float32, device=device)
        off_t = torch.zeros(len(batch_indices), dtype=torch.long, device=device)
    else:
        # ベクトル化された CSR ギャザー
        offsets_np = np.empty(len(batch_indices), dtype=np.int64)
        offsets_np[0] = 0
        if len(batch_indices) > 1:
            np.cumsum(lens[:-1], out=offsets_np[1:])

        # 各非ゼロ要素の元配列位置を計算
        pos = np.repeat(starts - offsets_np, lens) + np.arange(total, dtype=np.int64)
        idx_t = torch.from_numpy(d.idx[pos]).to(device, non_blocking=True)
        val_t = torch.from_numpy(d.val[pos]).to(device, non_blocking=True)
        off_t = torch.from_numpy(offsets_np).to(device, non_blocking=True)

    s_t = torch.from_numpy(d.s[batch_indices]).to(device, non_blocking=True)
    return idx_t, val_t, off_t, s_t


def iter_epoch_batches(
    d: Dataset,
    gpu_d: GpuDataset | None,
    perm: np.ndarray,
    targets: np.ndarray,
    targets_g: torch.Tensor | None,
    batch: int,
    device: torch.device,
):
    """1 エポック分のミニバッチ (idx, val, off, s, 目標, 重み) を perm の順に返す。
    GPU 常駐ならエポック分をまとめて GPU 上で詰めてから切り出し、そうでなければ CSR から都度切り出す"""
    if gpu_d is not None and targets_g is not None:
        perm_g = torch.from_numpy(perm).to(device)
        ep_idx, ep_val, ep_off_g, ep_off_np, ep_s, ep_tgt, ep_w = pack_epoch_gpu(gpu_d, perm_g, targets_g)
        n_perm = len(perm)
        for b0 in range(0, n_perm, batch):
            b1 = min(n_perm, b0 + batch)
            p0 = int(ep_off_np[b0])
            p1 = int(ep_off_np[b1])
            yield (
                ep_idx[p0:p1],
                ep_val[p0:p1],
                ep_off_g[b0:b1] - p0,
                ep_s[b0:b1],
                ep_tgt[b0:b1],
                ep_w[b0:b1],
            )
        return
    for b0 in range(0, len(perm), batch):
        batch_ids = perm[b0 : b0 + batch]
        idx_t, val_t, off_t, s_t = gather_batch(d, batch_ids, device)
        tgt_t = torch.from_numpy(targets[batch_ids]).to(device, non_blocking=True)
        w_t = torch.from_numpy(d.weight[batch_ids]).to(device, non_blocking=True)
        yield idx_t, val_t, off_t, s_t, tgt_t, w_t


@torch.no_grad()
def predict_all(
    model: nn.Module,
    d: Dataset,
    device: torch.device,
    batch_size: int = 8192,
    gpu_d: GpuDataset | None = None,
    use_amp: bool = False,
) -> np.ndarray:
    model.eval()
    n = len(d.s)
    out = np.empty(n, dtype=np.float32)
    amp_enabled = use_amp and device.type == "cuda"
    for start in range(0, n, batch_size):
        end = min(n, start + batch_size)
        p0 = int(d.off[start])
        p1 = int(d.off[end])
        if gpu_d is not None:
            off_t = gpu_d.off[start:end] - p0
            idx_t = gpu_d.idx[p0:p1]
            val_t = gpu_d.val[p0:p1]
            s_t = gpu_d.s[start:end]
        else:
            off_np = d.off[start:end] - p0
            idx_t = torch.from_numpy(d.idx[p0:p1]).to(device, non_blocking=True)
            val_t = torch.from_numpy(d.val[p0:p1]).to(device, non_blocking=True)
            off_t = torch.from_numpy(off_np).to(device, non_blocking=True)
            s_t = torch.from_numpy(d.s[start:end]).to(device, non_blocking=True)
        with torch.amp.autocast("cuda", dtype=torch.bfloat16, enabled=amp_enabled):
            probs = torch.sigmoid(model(idx_t, val_t, off_t, s_t))
        out[start:end] = probs.float().cpu().numpy()
    return out


def lambda_returns(d: Dataset, v: np.ndarray, lam: float) -> np.ndarray:
    """TD(λ) 収益を計算する（scripts/td-main.ts と完全一致）。
    NumPy でまとめて求める形（鎖の段ごと）も試したが、450 万局面で約 4 秒と、この逆順のループと同じ速さだった（2026-12-12）"""
    n = len(v)
    g = np.zeros(n, dtype=np.float32)
    next_idx = d.next_idx
    outcome = d.outcome
    explored = d.explored
    anchor = d.anchor
    one_minus_lam = 1.0 - lam

    for i in range(n - 1, -1, -1):
        if anchor[i] >= 0:
            continue
        j = int(next_idx[i])
        if j < 0:
            g[i] = outcome[i]
        elif explored[j]:
            g[i] = v[j]
        else:
            g[i] = one_minus_lam * v[j] + lam * g[j]

    mask = anchor >= 0
    if np.any(mask):
        g[mask] = g[anchor[mask]]
    return g


def bce_np(p: np.ndarray, y: np.ndarray) -> np.ndarray:
    q = np.clip(p.astype(np.float64), 1e-9, 1.0 - 1e-9)
    y64 = y.astype(np.float64)
    return -(y64 * np.log(q) + (1.0 - y64) * np.log(1.0 - q))


def auc_np(pred: np.ndarray, y: np.ndarray) -> float:
    n = len(y)
    if n == 0:
        return 0.5
    order = np.argsort(pred, kind="mergesort")
    y_sorted = y[order]
    pos_mask = y_sorted == 1.0
    pos = int(pos_mask.sum())
    neg = n - pos
    if pos == 0 or neg == 0:
        return 0.5
    ranks = np.arange(1, n + 1, dtype=np.float64)
    rank_sum = float(ranks[pos_mask].sum())
    return (rank_sum - pos * (pos + 1) / 2.0) / (pos * neg)


def holdout_loss(d: Dataset, v: np.ndarray, phases: set[int]) -> float:
    mask = (d.holdout == 1) & (d.explored == 0) & np.isin(d.phase, list(phases))
    if not np.any(mask):
        return 0.0
    return float(bce_np(v[mask], d.outcome[mask]).mean())


def report(label: str, d: Dataset, v: np.ndarray, targets: np.ndarray) -> None:
    parts: list[str] = []
    base_mask = (d.holdout == 1) & (d.explored == 0)
    for name, ph in (("全体", -1), ("end", 0), ("after", 1), ("imagined", 2)):
        if ph >= 0:
            mask = base_mask & (d.phase == ph)
        else:
            # end と after だけ（想像の局面の 2 と、entity_transformer.py の Policy だけを学ぶ局面の 3 は入れない）
            mask = base_mask & (d.phase < 2)
        n = int(mask.sum())
        if ph == 2 and n == 0:
            continue
        if n == 0:
            parts.append(f"{name}(0)")
            continue
        p = v[mask]
        y = d.outcome[mask]
        t = targets[mask]
        ll = float(bce_np(p, y).mean())
        td = float(bce_np(p, t).mean())
        a = auc_np(p, y)
        extra = ""
        if ph == 2:
            bias = float((p - t).mean()) * 100.0
            extra = f" 予測の平均 − 目標の平均 {bias:+.1f}%"
        parts.append(f"{name}({n}) 勝敗の交差エントロピー {ll:.4f} AUC {a:.3f} TD {td:.4f}{extra}")
    print(f"{label}: {' / '.join(parts)}", flush=True)


def clone_state(model: SparseValueNet) -> dict[str, torch.Tensor]:
    return {k: v.detach().cpu().clone() for k, v in model.state_dict().items()}


def parse_args() -> argparse.Namespace:
    p = argparse.ArgumentParser(description="PyTorch GPU 版 TD(λ) ValueNet トレーナー")
    p.add_argument("--model", required=True, help="初期モデル (.json または .vnbin)")
    p.add_argument("--data", default=None, help="自己対戦 JSONL（カンマ区切りまたは glob。--convert-only 時は不要）")
    p.add_argument("--out", required=True, help="出力モデル (.json または .vnbin)")
    p.add_argument("--bin-dtype", choices=["f16", "f32"], default="f16", help=".vnbin 出力時の精度")
    p.add_argument("--convert-only", action="store_true", help="学習せず --model を --out 形式に変換するだけ")
    p.add_argument("--lambda", dest="lam", type=float, default=0.7)
    p.add_argument("--epochs", type=int, default=10)
    p.add_argument("--lr", type=float, default=0.0003)
    p.add_argument("--min-lr", type=float, default=0.0)
    p.add_argument("--schedule", choices=["none", "cosine"], default="none")
    p.add_argument("--l2", type=float, default=0.001)
    p.add_argument("--batch", type=int, default=1024)
    p.add_argument("--holdout", type=float, default=0.1)
    p.add_argument("--fitA", type=int, default=1)
    p.add_argument("--ivWeight", type=float, default=1.0)
    p.add_argument("--imaginedWeight", type=float, default=1.0)
    p.add_argument("--ivRes", type=int, default=1)
    p.add_argument("--best", type=int, default=1)
    p.add_argument("--bestOn", default="end,after")
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--device", choices=["auto", "cpu", "cuda"], default="auto")
    p.add_argument("--cache", default=None, help="CSR データセットのバイナリキャッシュ (.npz) のパス")
    p.add_argument("--rules", default=None, help="自己対戦の記録のルールの指紋がこれと一致することを確かめる（svwb golden rules）")
    p.add_argument("--gpu-resident", choices=["auto", "on", "off"], default="auto", help="CSR 配列を GPU VRAM に常駐させるか")
    p.add_argument("--amp", action="store_true", help="CUDA で bfloat16 混合精度 (AMP) を有効にする")
    p.add_argument("--compile", action="store_true", help="torch.compile でモデルを最適化する")
    # 指定デッキ特化ファインチューニング用
    p.add_argument("--focus-deck", default=None, help="指定デッキ名（部分一致）の視点に重みを掛ける")
    p.add_argument("--focus-weight", type=float, default=3.0, help="focus-deck 視点の重み倍率")
    p.add_argument("--focus-only", action="store_true", help="focus-deck 視点の局面だけで学習する")
    p.add_argument("--anchor-l2", type=float, default=0.0, help="初期重みからの L2 距離ペナルティ（忘却防止）")
    p.add_argument("--dropZone", default=None, help="このゾーンの入力を 0 にして学ぶ（足したゾーンの効き目を分ける対照）")
    return p.parse_args()


def main() -> int:
    args = parse_args()
    t0 = time.perf_counter()

    if args.device == "auto":
        device = torch.device("cuda" if torch.cuda.is_available() else "cpu")
    else:
        device = torch.device(args.device)
    print(f"device: {device}", flush=True)

    torch.manual_seed(args.seed)
    rng = np.random.default_rng(args.seed)

    raw_model = load_model_file(args.model)

    if args.convert_only:
        model = SparseValueNet(raw_model, fit_a=False)
        out_dir = os.path.dirname(os.path.abspath(args.out))
        if out_dir:
            os.makedirs(out_dir, exist_ok=True)
        if args.out.endswith(".vnbin"):
            save_vnbin(args.out, model, dtype=args.bin_dtype)
        else:
            with open(args.out, "w", encoding="utf-8") as f:
                json.dump(model.to_raw_dict(), f, separators=(",", ":"))
        sz_mb = os.path.getsize(args.out) / (1024 * 1024)
        print(f"変換完了: {args.model} -> {args.out} ({sz_mb:.2f} MB, {time.perf_counter() - t0:.2f}s)", flush=True)
        return 0

    if not args.data:
        raise ValueError("--data が必要です（形式変換だけなら --convert-only を指定）")

    files = expand_data_files(args.data)
    d: Dataset | None = None
    cache_hit = False
    if len(files) == 1 and files[0].endswith(".npz"):
        d = load_dataset_cache(files[0])
        if d is None:
            raise ValueError(f"キャッシュ .npz の読み込みに失敗しました: {files[0]}")
        cache_hit = True
    else:
        fp = (
            dataset_fingerprint(
                files=files,
                holdout=args.holdout,
                iv_weight=args.ivWeight,
                imagined_weight=args.imaginedWeight,
                iv_res=(args.ivRes != 0),
                focus_deck=args.focus_deck,
                focus_weight=args.focus_weight,
                focus_only=args.focus_only,
            )
            if args.cache
            else None
        )
        if args.cache:
            d = load_dataset_cache(args.cache, expected_fp=fp)
            # ルールの指紋が --rules と違うキャッシュ（指紋を保存する前のものを含む）は使わず、記録から読み直して確かめる
            if d is not None and args.rules is not None and d.rules != args.rules:
                d = None
            if d is not None:
                cache_hit = True
        if d is None:
            d = load_data(
                files=files,
                holdout=args.holdout,
                iv_weight=args.ivWeight,
                imagined_weight=args.imaginedWeight,
                iv_res=(args.ivRes != 0),
                focus_deck=args.focus_deck,
                focus_weight=args.focus_weight,
                focus_only=args.focus_only,
                rules=args.rules,
            )
            if args.cache and fp is not None:
                save_dataset_cache(args.cache, d, fp)
                print(f"キャッシュを書き出しました: {args.cache}", flush=True)
    check_dataset_rules(d, args.rules, (args.cache or files[0]) if cache_hit else "自己対戦の記録")
    if args.dropZone:
        # キャッシュには元の値を残し、読んだ後に消す
        v_len = len(raw_model["vocab"])
        lo = raw_model["zones"].index(args.dropZone) * v_len
        hit = (d.idx >= lo) & (d.idx < lo + v_len)
        d.val[hit] = 0.0
        print(f"--dropZone {args.dropZone}: 入力 {int(hit.sum())} 個を 0 にした", flush=True)
    n = len(d.s)
    n_hold = int(d.holdout.sum())
    n_exp = int(d.explored.sum())
    n_img = int((d.anchor >= 0).sum())
    src_label = f"キャッシュ({args.cache or files[0]})" if cache_hit else f"{len(files)} ファイル"
    print(
        f"{src_label}: 局面 {n}（試合 {d.n_games}、確かめ用 {n_hold}、ランダム {n_exp}、"
        f"想像 {n_img}、介入試合 {d.n_iv_pairs}）、読み込み {time.perf_counter() - t0:.1f}s",
        flush=True,
    )

    gpu_d = try_make_gpu_dataset(d, device, args.gpu_resident)
    if gpu_d is not None:
        vram_mb = (
            d.off.nbytes + d.idx.nbytes + d.val.nbytes + d.s.nbytes + d.weight.nbytes
        ) / (1024 * 1024)
        print(f"GPU VRAM 常駐モード: 有効 ({vram_mb:.1f} MB)", flush=True)
    use_amp = bool(args.amp and device.type == "cuda")
    if use_amp:
        print("bfloat16 AMP: 有効", flush=True)

    best_on = set()
    for part in args.bestOn.split(","):
        part = part.strip()
        if part not in PHASE_OF:
            raise ValueError(f"--bestOn は end,after,imagined のカンマ区切り: {part}")
        best_on.add(PHASE_OF[part])

    model = SparseValueNet(raw_model, fit_a=(args.fitA != 0)).to(device)
    run_model: nn.Module = torch.compile(model) if args.compile else model

    # 初期重みのスナップショット（anchor-l2 用）
    anchor_params: list[tuple[nn.Parameter, torch.Tensor]] = []
    if args.anchor_l2 > 0.0:
        for name, param in model.named_parameters():
            if param.requires_grad and (name in ("w1", "w2") or name.endswith(".weight")):
                anchor_params.append((param, param.detach().clone()))

    # weight decay は w1・追加層の weight・w2 のみ（td-main.ts と同じ）
    decay_params = [model.w1, model.w2] + [lin.weight for lin in model.layers]
    no_decay_params = [model.b1, model.b2, model.c] + [lin.bias for lin in model.layers]
    if args.fitA != 0:
        no_decay_params.append(model.a)

    # td-main.ts の更新式: params -= lr * (adam_step + l2 * params)
    # PyTorch の AdamW は params -= lr * (adam_step + weight_decay * params) と等価
    optimizer = torch.optim.AdamW(
        [
            {"params": decay_params, "weight_decay": args.l2},
            {"params": no_decay_params, "weight_decay": 0.0},
        ],
        lr=args.lr,
        betas=(0.9, 0.999),
        eps=1e-8,
    )

    train_idx = np.nonzero((d.holdout == 0) & (d.explored == 0))[0]
    steps_per_epoch = max(1, (len(train_idx) + args.batch - 1) // args.batch)
    total_steps = steps_per_epoch * args.epochs
    scheduler = (
        torch.optim.lr_scheduler.CosineAnnealingLR(optimizer, T_max=total_steps, eta_min=args.min_lr)
        if args.schedule == "cosine"
        else None
    )

    # 予測（TD 目標・確かめ用の損失のもと）は bf16 にしない（精度が 3 桁ほどに落ちる。速くなる分も小さい）。--amp は学習の順伝播・逆伝播だけ
    v0 = predict_all(run_model, d, device, gpu_d=gpu_d, use_amp=False)
    # エポック末の予測と TD 目標は、そのまま次のエポックの目標に使う（重みが同じなので作り直さない）
    targets = lambda_returns(d, v0, args.lam)
    report("学習前", d, v0, targets)
    best_loss = holdout_loss(d, v0, best_on)
    best_epoch = 0
    best_state = clone_state(model) if args.best != 0 else None

    for epoch in range(args.epochs):
        ep_t0 = time.perf_counter()
        targets_g = torch.from_numpy(targets).to(device) if gpu_d is not None else None

        perm = rng.permutation(train_idx)
        run_model.train()
        loss_sum_t = torch.zeros((), dtype=torch.float64, device=device)

        for idx_t, val_t, off_t, s_t, tgt_t, w_t in iter_epoch_batches(
            d, gpu_d, perm, targets, targets_g, args.batch, device
        ):
            optimizer.zero_grad(set_to_none=True)
            with torch.amp.autocast("cuda", dtype=torch.bfloat16, enabled=use_amp):
                logits = run_model(idx_t, val_t, off_t, s_t)
                bce = F.binary_cross_entropy_with_logits(logits, tgt_t, reduction="none")
                loss = (w_t * bce).mean()

                if args.anchor_l2 > 0.0:
                    reg = torch.zeros((), device=device)
                    for param, init_val in anchor_params:
                        reg = reg + ((param - init_val) ** 2).sum()
                    loss = loss + 0.5 * args.anchor_l2 * reg

            loss.backward()
            optimizer.step()
            if scheduler is not None:
                scheduler.step()

            # td-main.ts と同じく a の下限を 0.005 に制限（GPU 同期なしで実行）
            with torch.no_grad():
                model.a.clamp_(min=0.005)

            loss_sum_t += bce.detach().sum(dtype=torch.float64)

        loss_sum = float(loss_sum_t.item())
        v_ep = predict_all(run_model, d, device, gpu_d=gpu_d, use_amp=False)
        targets = lambda_returns(d, v_ep, args.lam)
        ep_sec = time.perf_counter() - ep_t0
        cur_lr = optimizer.param_groups[0]["lr"]
        report(
            f"エポック {epoch + 1}（学習TD {loss_sum / max(1, len(train_idx)):.4f}、"
            f"a {model.a.item():.4f}、c {model.c.item():.3f}、lr {cur_lr:.2e}、{ep_sec:.1f}s）",
            d,
            v_ep,
            targets,
        )
        hl = holdout_loss(d, v_ep, best_on)
        if args.best != 0 and hl < best_loss:
            best_loss = hl
            best_epoch = epoch + 1
            best_state = clone_state(model)

    if args.best != 0 and best_state is not None:
        model.load_state_dict(best_state)
        on_label = "・".join(k for k, v in PHASE_OF.items() if v in best_on)
        ep_label = "学習前" if best_epoch == 0 else f"エポック {best_epoch}"
        print(f"確かめ用の局面（{on_label}）の交差エントロピー最小: {ep_label}（{best_loss:.4f}）を採用", flush=True)

    out_dir = os.path.dirname(os.path.abspath(args.out))
    if out_dir:
        os.makedirs(out_dir, exist_ok=True)
    if args.out.endswith(".vnbin"):
        save_vnbin(args.out, model, dtype=args.bin_dtype)
    else:
        out_dict = model.to_raw_dict()
        with open(args.out, "w", encoding="utf-8") as f:
            json.dump(out_dict, f, separators=(",", ":"))
    sz_mb = os.path.getsize(args.out) / (1024 * 1024)
    print(f"{args.out} に書き出しました（{sz_mb:.2f} MB、合計 {time.perf_counter() - t0:.1f}s）", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
