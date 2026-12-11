# shadowverseWB_ISMCTS

シャドウバース ワールズビヨンド（Shadowverse: Worlds Beyond）の対戦シミュレータと、その上で育てる対戦 AI です。
ローテーションのカードをすべて実装したルールエンジン（Rust）と、相手の手札を何通りも仮定して読む探索 AI、自己対戦で学んだ評価の補正を持ちます。

[wistery-k/Shadowverse-Wb-Sim](https://github.com/wistery-k/Shadowverse-Wb-Sim)（スターター向けのシミュレータ）を元にした改造版です。

> **非公式ファンプロジェクト**です。Cygames 社および関連企業とは一切関係ありません。
> ゲーム名・カード名・カードテキストの権利は各権利者に帰属します。
> 本リポジトリは画像・音源などのアセットを一切含みません。

## できること

- **ルールエンジン**: スターター（第1弾＋ベーシック）と、ローテーション（ベーシック＋直近6パック。第10弾の追加後は第5〜10弾）の全カード・トークン・クレストの能力（ローテーションから外れた第4弾も残している）。
  ルールの仕様と出典は [`docs/rules.md`](docs/rules.md)。決定的（シード付き乱数）で、決まった試合の結果をゴールデンテストで固定している
- **AI**:
  - 探索 AI: 相手の手札を何通りも引き直して、自分のターン末までのビームサーチと、相手のターンの読みで手を選ぶ。手で作った評価関数に、自己対戦の TD 学習で作った補正（小さなニューラルネットワーク）を足して点数にする
  - 貪欲法（1 手読み）・ランダム
- **自動対戦**: デッキ × AI の総当たりと勝率表（`npm run sim`）、AI の設定どうしの比較（`svwb compare`）、自己対戦の書き出しと補正の学習（`svwb td selfplay`・`npm run td`）
- **ブラウザの画面**: 人間 vs AI の対戦、デッキ構築、AI 対戦の勝率表とリプレイ、局面を編集して AI の考えを見るサンドボックス（サーバーなし。AI もブラウザの中で動く）。ヘッダーでフォーマット（スターター・ローテーション）を切り替える
- **デッキ**: スターターのデッキ（`data/decks`）と、第9弾環境のローテーションのデッキ 14 個（`data/decks-rotation-9`。プロリーグの公開デッキリストと攻略サイトの Tier 表から選んだ。出典は各ファイルの先頭）。第10弾環境のデッキ（`data/decks-rotation`）は実装後の情報が出てから作る

## 状況（2026-10-25）

| 項目 | 状況 |
| --- | --- |
| ルールエンジン | スターター・ローテーションとも全カード実装済み（第10弾「ニーゲルヘリア神殺事件」と新しい仕組み【証拠】まで。2026-10-27） |
| 探索 AI（スターター） | 貪欲法に約 7 割、補正なしの探索 AI に 5 割強勝つ。実験の記録は [`docs/ai-notes.md`](docs/ai-notes.md) |
| 探索 AI（ローテーション） | 第10弾環境の 14 デッキで、凍結した貪欲法の bot に 86.2%（1000 試合、2026-12-05。[`docs/yardstick.md`](docs/yardstick.md)）。補正は、第9弾環境の 14 デッキの自己対戦 6 万試合で学んだもの（2026-10-26。スターター用の補正に 94.5% 勝つ）の語彙を全カードに広げ、学んでいないカードを属性で埋めたもの（2026-12-05）。第10弾環境での学び直しはまだ。実験の記録は [`docs/ai-notes.md`](docs/ai-notes.md) |
| ブラウザの画面 | スターター・ローテーションとも、デフォルトデッキ・ランダムなデッキ・作ったデッキで対戦・AI 対戦。「人間との比較」はスターターだけ |

## AI 改装計画（高速化・省力化・高性能化）

探索 AI の学習・推論基盤を、以下の優先度で段階的に刷新する方針です（盤面・手札は順序非依存の集合であり 2D 空間局所性を持たないため 2D CNN は採用せず、軽量 MLP と小型 Entity Transformer の二層ハイブリッドを目標とします）。

| 優先度 | 施策 | 狙い |
| --- | --- | --- |
| **1** | Rust 推論の `f32` 化＋エンコード時直接加算化、GPU 学習のバイナリキャッシュ・VRAM 常駐・`bf16` AMP 対応 | 既存モデル互換を保ったまま推論・学習を高速化 |
| **2** | 小型 Entity Transformer（カード＝1 トークン、2〜3 層）＋ Pointer 型 Policy Head の導入（ターン末・MCTS 葉ノードのバッチ推論） | カード間相互作用・コンボ手順の表現力向上、属性・能力特徴による新弾への省力転移 |
| **3** | 補助タスク（相手手札予測・次ターンリーサル予測等）＋ Actor-Learner 非同期学習パイプライン | サンプル効率と不完全情報対応の強化、学習サイクル短縮 |
| **4** | 軽量ネットの NNUE 式差分更新＋量子化、深い MCTS 探索結果の蒸留 | 探索ノード数と評価精度のさらなる両立 |

### 実機接続・外部連携の改装計画

PC（Steam 版・1920×1080 ウィンドウ／ボーダーレス想定）の実機画面と既存 Rust 探索エンジンを連携させるため、**「知覚 → 状態維持 → 探索 → 実行」の 4 層分離アーキテクチャ**で段階的に実装する方針です（リーサル計算や厳密な損得勘定はすべて既存 Rust 探索エンジンに一任し、汎用エンドツーエンド操作モデルによる直接操作は採用しません）。

- **1. 知覚層（特化 CV 主体＋軽量 VLM フォールバック）**: 数値（体力・PP・攻体・墓場・証拠数）は固定 ROI＋軽量数字認識、カード識別は公式イラストの事前計算済み画像埋め込み検索、状態アイコンは色相マスク＋テンプレート判定で行う。軽量 VLM（`VLX-Decide-1.0-2B` 等）は毎フレームではなく、フェーズ判定や曖昧な UI 状態の分類に限定する。
- **2. 状態トラッカー（State Tracker）**: 単一フレームからは復元できない隠れ状態（残り山札・墓場・スペルブースト・連携・クレスト等）を正確に維持するため、既知の自分デッキを初期状態とし、観測イベント（ドロー・プレイ・攻撃・進化）で `GameState` を逐次更新しつつ実画面と照合する。
- **3. 思考層（Rust 常駐サーバー `svwb serve`）**: stdin/stdout の JSON Lines（`ping` / `legal` / `apply` / `think`）で局面を受け取り、モデルをメモリ常駐させたまま `Thought`（最善手・リーサル判定・ターン終了までの手順列 `steps`・評価内訳）を高速返却する。
- **4. 実行層（2 モード出力）**: 透明クリックスルー・オーバーレイによる手順表示（矢印・番号・評価値）を基本とし、決定論的な自動操作（アニメーション待機＋不一致時即停止の安全弁付き FSM）はローカル検証（プラクティス／CPU戦等）に限定する。

| Step | 内容 | 状況 |
| --- | --- | --- |
| **Step 1** | Rust 常駐思考サーバー `svwb serve` の実装・JSONL 往復検証 | **済（2026-12-11）** |
| **Step 2** | DXGI 画面キャプチャ・1920×1080 ROI キャリブレーション・数値／盤面スロット抽出 | 未着手 |
| **Step 3** | カードイラスト埋め込み DB 構築・ステートフル状態トラッカーの実装と 1 試合通し検証 | 未着手 |
| **Step 4** | 透明オーバーレイ表示の結合（リアルタイム手順・リーサル描画） | 未着手 |
| **Step 5** | ローカル検証用 FSM 自動操作ドライバ＋不一致時停止（Fail-Closed）の実装 | 未着手 |

## 動かし方

Node と Rust（cargo）が要ります。WASM 向けのターゲットを入れておきます（`rustup target add wasm32-unknown-unknown`）。
`npm test`・`npm run dev`・`npm run build` は先にエンジンの WASM を作ります（`npm run wasm`）。

```sh
npm install
npm run dev        # 開発サーバー（ブラウザの画面）
npm test           # テスト
npm run typecheck  # 型チェック
npm run build      # 本番ビルド（dist/）
npm run fetch-cards # 公式カード一覧APIのレスポンスを data/raw/ に取得（全カード。1 秒ずつ待って取る）
npm run cards      # data/raw/*.json から data/cards.json・crests.json を生成
py -I scripts/fetch_cards.py --out <フォルダ>  # data/raw/*.json を パック名/クラス名/cards.json に分けて書き出す（閲覧用。Python が要る）
npm run sim        # デフォルトデッキの AI 同士の総当たり（例: npm run sim -- --games 50 --agents greedy,random。ローテーションのデッキは --format rotation）
npm run compare    # 探索 AI の設定同士の比較（例: npm run compare -- 105 '{}' '{"lethal":false}'）
                   # sim と compare は試合を CPU のコア数だけ並列に行う（並列数は環境変数 THREADS で指定）
npm run sim-report # sim の --json の結果（--shard で分けたものも）を Markdown の表にまとめる
npm run game       # 1試合だけ行い、行動の列を表示する（リプレイ画面の「再現に必要な情報」のコマンド）
npm run svwb       # Rust 版の CLI（ゴールデンテスト・計測・自己対戦・比較。rust/README.md）
npm run td         # 評価の補正の学習（自己対戦は svwb td selfplay）
npm run pack-run   # 1 回分の出力（自己対戦・モデル・ログ）を、共有フォルダに上げる .tar.gz にまとめる
```

各コマンドが受け付ける引数の一覧は [`docs/commands.md`](docs/commands.md) にあります。
ローテーションのデッキで補正を学び直す一連の手順は `bash scripts/rotation-retrain.sh <作業フォルダ>`（中身はファイルの先頭）です。

### 本番 6 万試合の自己対戦・GPU 学習手順（17 ゾーン＋Policy＋Belief）

PyTorch（CUDA）環境がある場合、チャンク単位（例: 3,000 試合 × 20 チャンク＝60,000 試合）で自己対戦データを生成し、同一データから 17 ゾーン MLP（`.vnbin`）と小型 Entity Transformer（`.etbin`）の両方を学習できます。

0. **出発点のモデルを今の入力の並び（17 ゾーンと、2026-12-11 に足した山札・手札のバフ・証拠・能力を失ったカード等の数値の入力）に広げる**（自己対戦はモデルが持つ入力しか書き出さないので、広げないと足した入力がデータに現れない）:
   ```sh
   npm run td -- extend --model data/value-net-rotation.json --out <作業フォルダ>/m0.json
   python scripts/td_train_gpu.py --model <作業フォルダ>/m0.json --out <作業フォルダ>/m0.vnbin --convert-only
   ```
   足したゾーンの重みは 0 なので、補正は元のモデルと同じです。

1. **自己対戦データの生成**（チャンク `i = 0..19` ごとに `--start` を 3,000 ずつずらして実行）:
   ```sh
   svwb td selfplay --model <作業フォルダ>/m0.vnbin --games 3000 --start <開始シード> \
     --eps 0.1 --opp beam --iv 3 --ivZone both --imagined 2 --sampling default \
     --policy 1 --belief 1 --decks <デッキ一覧> --out <作業フォルダ>/data/r<i>.jsonl
   ```
2. **17 ゾーン MLP（`.vnbin`）の GPU 学習**（`--cache` で 2 回目以降の読み込みを高速化）:
   ```sh
   python scripts/td_train_gpu.py \
     --model <作業フォルダ>/m0.vnbin \
     --data "<作業フォルダ>/data/r*.jsonl" \
     --cache <作業フォルダ>/data/cache_v17.npz \
     --out <作業フォルダ>/m2-v17.vnbin \
     --epochs 12 --batch 2048 --lr 0.0005 --schedule cosine --l2 0.001 \
     --best 1 --bestOn end,imagined --ivRes 0 --device cuda
   ```
3. **17 ゾーン Entity Transformer＋PointerPolicy＋OpponentBelief（`.etbin`）の GPU 学習**:
   ```sh
   python scripts/entity_transformer.py \
     --model <作業フォルダ>/m0.vnbin \
     --cards data/cards.json \
     --data "<作業フォルダ>/data/r*.jsonl" \
     --out <作業フォルダ>/et-v2.pt \
     --out-etbin <作業フォルダ>/et-v2.etbin \
     --epochs 8 --batch 1024 --lr 0.001 --policy-weight 0.5 --belief-weight 0.3 --device cuda
   ```
   Policy は、場と手札の並び（自己対戦の `"b"`・`"h"`。`--board 1` が既定）がある局面だけで学びます。
   OpponentBelief（相手の手札の予測）は学習の補助損失だけで、`.etbin` には書き出さず、探索（相手の手札の引き直し）にもまだ使いません。
4. **勝率比較は 1 つずつ足して切り分ける**（まとめて入れると、どれが効いたか分からない）:
   ```sh
   # (a) Entity Transformer を葉の評価だけに入れる（MCTS なし）
   svwb compare 500 \
     '{"valueNet":"<作業フォルダ>/m2-v17.vnbin","leafValueNet":"<作業フォルダ>/et-v2.etbin"}' \
     '{"valueNet":"<作業フォルダ>/m2-v17.vnbin"}' --decks <デッキ一覧>
   # (b) 採用した後で、MCTS と Policy prior を 1 つずつ足す（例: MCTS＋Policy prior）
   svwb compare 500 \
     '{"valueNet":"<作業フォルダ>/m2-v17.vnbin","leafValueNet":"<作業フォルダ>/et-v2.etbin","policyPriorMix":0.5,"mcts":{"sims":32,"rootK":8,"depth":2}}' \
     '{"valueNet":"<作業フォルダ>/m2-v17.vnbin","leafValueNet":"<作業フォルダ>/et-v2.etbin"}' --decks <デッキ一覧>
   ```
   勝った候補は、選ぶのに使っていない試合番号で確かめ直してから採用します（CLAUDE.md の 8 項）。

## ディレクトリ構成

```
rust/
  engine/   ルールエンジンと AI（UI 非依存・決定的・シード付き乱数）。自己対戦・比較の CLI（svwb）
  wasm/     ブラウザ・Node から呼ぶ WASM
src/
  engine/   局面の型・能力の DSL と、WASM のエンジンを呼ぶ関数
  cards/    カード定義（data/cards.json からの読み込みと検証）・能力の定義（rotation/ がローテーションのカード）
  ai/       選べる AI の一覧と、AI の思考を行う Web Worker
  ui/       ブラウザ UI
  sim/      AI vs AI の自動対戦ランナー
data/
  cards.json・crests.json  カードデータ（scripts/convert-cards.ts で生成）
  decks/           スターターのデッキ（data/decks/README.md）
  decks-rotation/  ローテーションのデッキ（data/decks-rotation/README.md）
  decks-rotation-9/  第9弾環境のローテーションのデッキ（data/decks-rotation-9/README.md）
  value-net.json   学習した評価の補正（スターター）
  value-net-rotation.json  学習した評価の補正（ローテーション。どちらかのデッキがローテーションの試合で使う）
  raw/             公式カード一覧APIのレスポンス（コミットしない）
docs/
  rules.md          実装するルールの仕様メモ（出典付き）
  ai-notes.md       AI の実験記録（試したこと・結果・採否）
  commands.md       コマンドと引数の一覧
  rotation-authoring.md  ローテーションのカードの能力の書き方
tests/
scripts/
```

## CI

`main` を含むすべての push と PR で、`.github/workflows/ci.yml` が TypeScript の型チェック・テスト・ビルドと、Rust の書式・lint・テスト（ゴールデンテストを含む）を回します。
`main` への push ごとに「自動対戦」ワークフロー（`.github/workflows/auto-match.yml`）が、探索 AI どうしでデフォルトデッキの総当たりを回し、勝率表を Actions の実行結果のサマリーに出します。

GitHub Pages には公開しません。

## ライセンス

未定です。元のリポジトリにもライセンスの記載がなく、カードデータの取り扱いが確定してから決めます。
