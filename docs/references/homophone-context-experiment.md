# 同音語ベンチでの文脈補正の実験

2026年12月9日の探索的な実験。一般の入力での改善を確定するものではなく、配布する基礎モデルは変更しない。

## 情報元と謝辞

この検討のきっかけと同音語の評価データは、mtgto 氏が作成・公開した [ja-homophone-bench](https://github.com/mtgto/ja-homophone-bench) による。同じ作者の [macSKK](https://github.com/mtgto/macSKK) を使った文脈依存の候補並べ替えの比較を、評価の着眼点として参考にした。データセットと比較結果の公開に感謝する。本書の精度の数値は Kanaemi で再測定したもの。

使用版は [`bbbfbda2dcf9071f33b67fb7650023d779f50b34`](https://github.com/mtgto/ja-homophone-bench/tree/bbbfbda2dcf9071f33b67fb7650023d779f50b34)。各ファイルを次のように使った。

| ファイル | 用途 | 出典・ライセンス |
| --- | --- | --- |
| `wikipedia-train.jsonl`・3,476文 | 補正の学習と記事単位の検証分割 | 日本語版 Wikipedia の寄稿者による記事を上流が加工。CC BY-SA 4.0 |
| `wikipedia.jsonl`・1,511問 | 評価だけに使用 | 日本語版 Wikipedia の寄稿者による記事を上流が加工。CC BY-SA 4.0 |
| `ijidokun.jsonl`・1,242問 | 評価だけに使用 | 文化庁の異字同訓の用例と、so-5699 氏の読み・文脈データを上流が加工。CC BY 4.0 |

異字同訓の元資料は、文化審議会国語分科会の [「『異字同訓』の漢字の使い分け例」（平成26年2月21日）](https://www.bunka.go.jp/seisaku/bunkashingikai/kokugo/hokoku/pdf/ijidokun_140221.pdf)。読みと先行文脈は [so-5699 氏が公開したデータ](https://github.com/azooKey/AzooKeyKanaKanjiConverter/issues/387) に由来し、先行文脈は AI で生成されたもの。Wikipedia の元記事と版番号は各行の `title` と `revision` で示される。単語分割・読みの推定や AI による問題選別には誤りが残り得るという [上流の注意点](https://github.com/mtgto/ja-homophone-bench/blob/bbbfbda2dcf9071f33b67fb7650023d779f50b34/README.md#注意点) も評価の制約として引き継ぐ。

[上流の LICENSE](https://github.com/mtgto/ja-homophone-bench/blob/bbbfbda2dcf9071f33b67fb7650023d779f50b34/LICENSE.md) は、データと MIT ライセンスのスクリプトを分けている。本実験では JSONL を外部入力として使い、選択・分割・候補表記への変換と予測の付加を行った。データそのものをこのリポジトリに取り込んではいない。

追加の文章は、このリポジトリが既に取り込んでいる以下の7ソース ID から抽出した。FineWeb-2 の2区分を別々のソース ID と数えている。

- 青空文庫：[`aozora-text`](../../notices/aozora-text.txt)
- FineWeb-2：[`fineweb2-jpn`](../../notices/fineweb2-jpn.txt)、[`fineweb2-jpn-train`](../../notices/fineweb2-jpn-train.txt)
- e-Gov 法令検索：[`egov-all-xml`](../../notices/egov-all-xml.txt)
- Python ドキュメント日本語版：[`pydocs-ja`](../../notices/pydocs-ja.txt)
- Ruby リファレンスマニュアル（るりま）：[`rurema`](../../notices/rurema.txt)
- ウィキニュース日本語版：[`wikinews-ja`](../../notices/wikinews-ja.txt)

各ソースの URL・著作権表示・利用条件はリンク先の既存の通知を参照する。

## 方法

基礎モデルの点数を固定し、確定済みの文章の末尾32文字と候補の表記から補正だけを学習した。特徴は本体の `context_feature_indices` で作る。学習には `wikipedia-train.jsonl` と、既存コーパスの Wikipedia 以外の7ソースから各20文書を使った。

学習用 Wikipedia の記事名の XXH3-64 が5で割り切れる記事を検証用にする。別分野は既存の文書分割に従って各ソースの先頭3文書を検証用、別の先頭3文書を評価用に取り、1文書あたり最大500単位を使う。学習用は140文書・44,315単位、検証用は21文書・7,250単位、評価用は21文書・5,800単位だった。Wikipedia は学習37,189単位、検証9,234単位だった。

22ビットの特徴ハッシュで、基礎スコアを固定した softmax の損失を AdaGrad で3周学習する。学習率は0.3、観測した特徴の勾配に加える L2 係数は0.1。補正の強さは検証用の Wikipedia と別分野の Top-1 の増加幅の和で選び、別分野の検証で退行する設定は選ばない。選ばれた強さは0.5。強さを選んだ後、検証用も含めて学習し直す。

評価問題は1問ごとに状態を戻す。`context` と `left` およびその先行確定トークンを使い、`right` と `choices` は使わない。基礎辞書が出すすべての候補を実際のエンジンで並べる。

## 結果

| 評価 | 件数 | 基礎モデル Top-1 | 補正あり Top-1 | 不正解から正解 | 正解から不正解 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Wikipedia | 1,511 | 68.3% | 73.5% | 108 | 29 |
| 異字同訓 | 1,242 | 61.4% | 61.7% | 32 | 28 |
| 既存の文脈付き単語チェック | 904 | 60.2% | 60.3% | 9 | 8 |
| 別分野の文章サンプル | 5,800 | 90.2% | 90.4% | 36 | 26 |

基礎辞書の正解候補収録率は、Wikipedia が100%、異字同訓が99.4%。主な改善対象は候補の順位だった。

Wikipedia の記事単位の再標本化では増加幅の95%区間が約3.8〜6.7ポイント。他の評価の増加は小さく、改善を断定できない。基礎モデルには Wikipedia 由来の学習があり、ベンチマークの集計も実験中に繰り返し見ている。上の区間はこの探索・選択による偏りを含めた保証ではない。別分野サンプルも各ソース3文書ずつで、会話やメールを代表するとは言えない。

## 再現

この実験の基礎辞書・モデルは kanaemi-dict の `96a788ce6be71df7e0806b02da373e05580efceb`、データは [ja-homophone-bench](https://github.com/mtgto/ja-homophone-bench) の `bbbfbda2dcf9071f33b67fb7650023d779f50b34` を使った。本体の依存リビジョンは `Cargo.toml` に固定している。

既存の `build/docs.jsonl` と `build/units.jsonl` を用意し、ベンチマークの指定した版を `build/ja-homophone-bench` に置いてから開発環境で実行する。

```sh
just homophone-sample build build/homophone
just homophone build/ja-homophone-bench build/homophone
```

`report.json` は条件、検証用の比較、基準値、補正後の数値、入力と出力の SHA-256 を持つ。問題ごとの予測は `*-predictions.jsonl` に保存する。`ranking-context.model` は学習した基礎モデルとの照合情報を含む。補正ファイルだけを違う版の基礎モデルに使い回さない。

データのライセンスは異字同訓が CC BY 4.0、Wikipedia が CC BY-SA 4.0。コマンドは元リポジトリの README と LICENSE を出力先へコピーし、Wikipedia の予測には `title` と `revision` を残す。データと生成物の配布時には [上流のライセンスと出典表示](https://github.com/mtgto/ja-homophone-bench/blob/main/LICENSE.md) に従う。元の実験 PR にはデータ・モデル・コーパスをコミットしていない。正式配布用の補正は、別のリリース変更で `dictionaries/base-context.model` と出典記録にまとめる。
