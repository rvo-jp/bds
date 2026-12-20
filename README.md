# BDS workspace

Minecraft Bedrock Dedicated Serverの軽量な管理プログラムと、その開発・配布ツールです。

| 正本 | 担当 |
| --- | --- |
| [`bdsctl/`](bdsctl/README.md) | サーバー用Rustプログラム・設定例・OS連携の配置物・運用文書 |
| [`xtask/`](xtask/README.md) | 開発PC・CI用のRustツール、受入試験と試験用adapter |

ローカルの実行ツールは`cargo xtask`へ集約します。Pythonやローカル用シェルスクリプトを併設しません。サーバーへ配布するのは`bdsctl`と設定用の配置物だけで、xtask・ソース・コンパイラーは常設しません。

```sh
cargo xtask check
cargo xtask stage root@192.0.2.10
# 停止の案内を済ませてから
cargo xtask deploy root@192.0.2.10 BUNDLE_DIR COMMIT
```

通常の`cargo build`は`bdsctl`をビルドします。workspace全体の検査は`cargo xtask check`を使います。[設計](bdsctl/docs/design.md)にmoduleの責務と守る条件をまとめています。

ワールド、秘密情報、個別の作業記録、一時生成物をGitへ保存しません。履歴はGit、採用版の配布物と検証結果はGitHub Actions・Releaseで管理します。

コードと文書は[MIT License](LICENSE)です。
