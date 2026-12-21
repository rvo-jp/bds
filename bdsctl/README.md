# bdsctl

Linux上のMinecraft Bedrock Dedicated Serverを、少ない常駐処理で管理するRust製プログラムです。対象は1台・1ワールド、systemd、cgroup v2、NetherNetのTCP受付を備えたBDSです。

## 動作

- **監督**：BDSを子プロセスとして起動し、ログ・コンソール操作・停止要求・終了通知を待ちます。起動完了後の定期的な正常性確認は行いません。
- **バックアップ**：毎朝04:30（日本時間）にゲーム内予告 → 正常停止 → スナップショット作成 → 元の稼働状態へ復帰します。
- **更新**：毎時00分を基準に最大5分ずらして新版を確認します。新版があれば取得・予告・正常停止・バックアップ・適用・起動確認まで実行し、失敗時は変更前へ戻します。
- **Discord**：署名付きHTTP要求で`/restart`と`/reboot`を受け付けます。許可ユーザー・ロールと本人の確認を必要とし、入退室・起動・停止・異常を通知します。

手動停止中のMinecraftは定期処理で勝手に起動しません。バックアップはVPS内に保存し、日次14回と手動・更新前14回を別枠で保持します。保護済み世代は自動削除しません。本番の保存先・実行ユーザー・systemd定義名は標準配置を使います。運用設定の既定値は`Config::default()`が正本で、`bdsctl --default-config`から確認できます。

## 日常の操作

```sh
sudo bdsctl status
sudo bdsctl network-check
sudo bdsctl console 'list'
sudo bdsctl restart
sudo bdsctl backup
sudo bdsctl snapshots
sudo bdsctl maintenance-begin
# 正常停止後にワールド・設定・アドオンを編集
sudo bdsctl maintenance-end
```

`status`の成功は情報取得の成功です。実際のクライアントから接続できることは、Minecraftで確認してください。コンソールの実行結果はMinecraftのログへ出ます。

`network-check`は要求時だけTCP/UDP設定・UFWの公開受信指定・IPBAN/IP履歴の受信対象ポートを部分照合し、一致・不一致・未確認を表示します。外部からの参加成功は保証しません。

`check-update`は新版の有無だけを確認します。`update`は新版がある場合だけ取得・適用し、失敗済みの版を明示的に再試行する場合は`retry-update`を使います。元から停止中なら取得後の適用を保留します。

## 読む場所

| 目的 | 文書 |
| --- | --- |
| 新規設置・管理プログラムの更新 | [配布・設置](../xtask/docs/deployment.md) |
| 保守・復元・Discord設定・障害対応 | [運用](docs/operations.md) |
| moduleの責務と守る条件 | [設計](docs/design.md) |
| 開発時とCIの検証 | [検証](../xtask/docs/testing.md) |
| 通信元の拒否 | [IPBAN](docs/firewall.md) |
| 通信元IPの履歴と手動照合 | [IP履歴](docs/ip-history.md) |

設定は本番の`/etc/bds/config.toml`、Webhook URLは`/etc/bds/webhook`へ置きます。[設定例](assets/bds.toml.example)のID・公開鍵や文書のホスト名はダミーです。Gitへワールド・秘密情報・個別の作業記録を置きません。

本番には検証済みバイナリだけを設置し、ソース・コンパイラー・Gitチェックアウトを置きません。履歴はGit、配布物と検証結果はGitHub Actions・Releaseで管理します。

## ライセンス

コードと文書は[MIT License](../LICENSE)です。Minecraft本体と依存ライブラリは、それぞれの提供元の条件に従います。
