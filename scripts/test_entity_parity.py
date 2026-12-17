#!/usr/bin/env python3
"""Rust の推論（rust/engine/src/ai/entitynet.rs）と学習（scripts/entity_transformer.py）の特徴量が一致するかを確かめる。

乱数で初期化した小さな Entity Transformer を .etbin（f32）に書き出し、`svwb td selfplay --etCheck` で数試合打って、
各局面に推論の値（"ze"。評価の点数の単位の補正）と Policy のロジット（"zp"）を書かせる。学習側が同じ記録から作った
特徴量で同じモデルを計算し、局面ごとに比べる。特徴量（トークンのカード・ゾーン・動的特徴・スカラー・山札と墓地のサマリー・
手札の並び）のどこかがずれると値が食い違う。Value はトークンの並びに影響されないので、手札の並び（Policy の指し先）は
Policy のロジットで確かめる。わざと特徴量を 1 か所ずらすと差が許容幅を大きく超えること（感度）も確かめる。

学習側は山札と墓地のサマリーを記録の "x" の myDeck・oppGrave・myGrave のゾーンから作るが、推論はいつも足す。
リポジトリの data/value-net.json はそのゾーンを持たない（14 ゾーン）ので、重み 0 で 3 ゾーンを足した 17 ゾーン版
（ValueNet の値は変わらない）で自己対戦させる。本番の学習データも 17 ゾーンのモデル（m0.vnbin 等）で作る。

  python -m unittest scripts/test_entity_parity.py      （リポジトリの直下で。torch が要る）

ビルドした svwb は環境変数 SVWB_BIN（既定 rust/target/release/svwb[.exe]）。無ければ飛ばす（ビルドは重いので自動ではしない）
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest

import numpy as np

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, HERE)

try:
    import torch

    import entity_transformer as ET
except ImportError:  # torch の無い環境では飛ばす
    torch = None  # type: ignore[assignment]
    ET = None  # type: ignore[assignment]

# 許容幅。学習側は動的特徴を float16 で持つ（推論は f32）ので、その丸めの分だけずれる
TOL_VALUE = 0.05  # 評価の点数の単位（勝率のロジットで 0.05 × a ≈ 1e-3）
TOL_POLICY = 1e-3  # ロジット
# 感度の確かめ: 特徴量を 1 か所ずらしたときの差は、許容幅のこの倍より大きいこと。
# 差の大きさは乱数で初期化したモデルしだい（行動の種類を 13 に増やした 2026-12-17 の後は 0.357 = 許容幅の 7 倍。それまでは 10 倍超）
SENSITIVITY = 5.0


def svwb_bin() -> str:
    exe = "svwb.exe" if os.name == "nt" else "svwb"
    return os.environ.get("SVWB_BIN") or os.path.join(ROOT, "rust", "target", "release", exe)


SUMMARY_ZONES = ("myDeck", "oppGrave", "myGrave")


def with_summary_zones(raw: dict, path: str) -> None:
    """ValueNet のモデル raw に山札・墓地のゾーンを重み 0 で足して path に書く（値は変わらず、記録の "x" にサマリーが載る）。
    w1 は入力の行ごと（ゾーン × 語彙 → スカラー → 場）に hidden 個ずつ並ぶ"""
    zones = list(raw["zones"])
    if all(z in zones for z in SUMMARY_ZONES):
        out = raw
    else:
        add = [z for z in SUMMARY_ZONES if z not in zones]
        cut = len(zones) * len(raw["vocab"]) * int(raw["hidden"])
        w1 = raw["w1"]
        out = dict(raw)
        out["zones"] = zones + add
        out["w1"] = w1[:cut] + [0.0] * (len(add) * len(raw["vocab"]) * int(raw["hidden"])) + w1[cut:]
    with open(path, "w", encoding="utf-8") as f:
        json.dump(out, f)


def forward(net, d, dyn_shift: float = 0.0) -> tuple[np.ndarray, np.ndarray]:
    """d.check_idx の局面の、補正の値（評価の点数の単位）と Policy のロジット [K, MAX_POLICY_ACTIONS]。
    dyn_shift は感度の確かめ用（自分の場のトークンの攻撃力の特徴をずらす）"""
    cpu = torch.device("cpu")
    ids = d.check_idx
    cid, zid, dyn, msk, sc, s, _ = ET.EntityBatcher(d, cpu, "off").take(ids)
    if dyn_shift:
        dyn = dyn.clone()
        dyn[..., 1] += dyn_shift * (zid == ET.ZONE_MY_BOARD).float()
    s_idx, s_w, s_off, s_msk = ET.gather_summary_batch(d, ids, cpu)
    with torch.no_grad():
        s_vecs = net.compute_summary_vecs(s_idx, s_w, s_off, len(ids))
        h = net.encode_tokens(cid, zid, dyn, msk, sc, s_vecs, s_msk)
        full_msk = torch.cat([msk, s_msk], dim=1)
        # 推論の補正は (c + z) / a（s を足す前）
        logit = net.value_from_hidden(h, full_msk, torch.zeros_like(s))
        z = (logit / net.a).double().numpy()
        pt = torch.from_numpy(d.pol_type[ids]).long()
        ps = torch.from_numpy(d.pol_src[ids]).long()
        pd = torch.from_numpy(d.pol_dst[ids]).long()
        p = net.policy_head(h, pt, ps, pd).double().numpy()
    return z, p


@unittest.skipIf(torch is None, "torch が無い")
class EntityParityTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        exe = svwb_bin()
        if not os.path.exists(exe):
            raise unittest.SkipTest(f"svwb が無い（{exe}。SVWB_BIN で指定できる）")
        cls.tmp = tempfile.TemporaryDirectory()
        with open(os.path.join(ROOT, "data", "value-net.json"), encoding="utf-8") as f:
            base = json.load(f)
        model_path = os.path.join(cls.tmp.name, "value-net-17.json")
        with_summary_zones(base, model_path)
        raw = ET.load_model_file(model_path)
        vocab, zones, scalars = raw["vocab"], raw["zones"], raw["scalars"]

        torch.manual_seed(0)
        net = ET.EntityTransformerNet(
            vocab_size=len(vocab),
            n_scalars=len(scalars),
            d_model=32,
            n_heads=4,
            n_layers=2,
            static_card_table=ET.build_static_card_table(vocab, os.path.join(ROOT, "data", "cards.json")),
            init_a=float(raw.get("a", 0.05)),
            init_c=float(raw.get("c", 0.0)),
        )
        # Value Head の最終層は 0 で始まる（どの局面も補正 0 になって比べられない）ので乱数にする
        torch.nn.init.normal_(net.value_head[-1].weight, std=0.5)
        torch.nn.init.normal_(net.value_head[-1].bias, std=0.5)
        net.eval()
        etbin = os.path.join(cls.tmp.name, "parity.etbin")
        ET.save_etbin(
            etbin,
            net,
            vocab=vocab,
            zones=zones,
            scalars=scalars,
            base_weights=raw.get("baseWeights", {}),
            dtype="f32",
            include_policy=True,
        )

        out = os.path.join(cls.tmp.name, "parity.jsonl")
        subprocess.run(
            # --policy 2: ターンの途中の手（選択待ちの指し先も）の Policy のロジットも比べる
            [exe, "td", "selfplay", "--model", model_path, "--games", "4", "--policy", "2",
             "--etCheck", etbin, "--out", out],
            check=True,
            cwd=ROOT,
            capture_output=True,
        )
        cls.d = ET.load_entity_data([out], vocab, zones, len(scalars), holdout=0.0)
        cls.net = net
        cls.z, cls.p = forward(net, cls.d)

    @classmethod
    def tearDownClass(cls) -> None:
        cls.tmp.cleanup()

    def test_samples_present(self) -> None:
        self.assertIsNotNone(self.d.check_idx, '記録に "ze" が無い（--etCheck が効いていない）')
        self.assertGreater(len(self.d.check_idx), 50)
        self.assertGreater(int(np.isfinite(self.d.check_p[:, 0]).sum()), 10, 'Policy の "zp" のある局面が少ない')
        mid_turn = self.d.phase[self.d.check_idx] == ET.PHASE_POLICY_ONLY
        self.assertGreater(
            int((mid_turn & np.isfinite(self.d.check_p[:, 0])).sum()), 50, 'ターンの途中の手（"pol"）が少ない'
        )
        self.assertEqual(float(self.d.weight[mid_turn].max()), 0.0, "ターンの途中の手は勝敗を学ばない")
        self.assertTrue(self.d.sum_mask[self.d.check_idx].any(), "学習側に山札・墓地のサマリーが無い（モデルのゾーン）")

    def test_value_matches(self) -> None:
        diff = np.abs(self.z - self.d.check_z)
        worst = int(np.argmax(diff))
        self.assertLessEqual(
            float(diff.max()),
            TOL_VALUE,
            f"局面 {int(self.d.check_idx[worst])}: 学習側 {self.z[worst]:.6f}、推論 {self.d.check_z[worst]:.6f}",
        )
        # 値がばらついていること（どの局面も同じ値なら比べたことにならない）
        self.assertGreater(float(np.std(self.d.check_z)), 20 * TOL_VALUE)

    def test_policy_matches(self) -> None:
        mask = np.isfinite(self.d.check_p) & (self.d.pol_mask[self.d.check_idx] != 0)
        diff = np.abs(self.p - self.d.check_p)[mask]
        self.assertGreater(diff.size, 0)
        self.assertLessEqual(float(diff.max()), TOL_POLICY)

    def test_sensitive_to_feature_shift(self) -> None:
        # 自分の場のトークンの攻撃力の特徴を 1 点分（/5）ずらすと、許容幅を大きく超えて食い違うこと
        z, _ = forward(self.net, self.d, dyn_shift=0.2)
        self.assertGreater(float(np.abs(z - self.d.check_z).max()), SENSITIVITY * TOL_VALUE)


if __name__ == "__main__":
    unittest.main()
