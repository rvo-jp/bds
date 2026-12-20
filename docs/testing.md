# 検証

試験は、管理操作のinterfaceから観測できる結果と、データを守る条件を検証します。内部の呼出順だけを固定する試験や、完了した単発作業の試験は置きません。

## 開発PC

Rust 1.96以上とPython 3を使います。Pythonの追加パッケージは不要です。

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
python3 -m unittest discover -s tests -p 'test_*.py' -v
```

Rustの試験は設定・保存世代・版取得と展開・通知・Discordの認可と確認・中断記録を扱います。配布試験はソース不要の成果物検証と、設置失敗・中断時の管理ファイル復旧を扱います。

## Linuxの隔離試験

root、systemd、cgroup v2、rsync、zstd、iproute2、nftables、UFW、rsyslogが必要です。共有ホストで本番への試験を行わず、CIの使い捨て環境で実行してください。

```sh
cargo build --release --locked --bins --examples
sudo python3 tests/acceptance/linux.py target/release/bdsctl target/release/examples
sudo python3 tests/acceptance/firewall.py deploy/ufw-ipban.nft.example
sudo python3 tests/acceptance/ip_history.py deploy/ufw-ip-history.nft.example deploy/ufw-ipban.nft.example
sudo python3 tests/acceptance/ip_history_integration.py
```

| 対象 | 守る条件 |
| --- | --- |
| 監督 | 子自身のTCP待受・コンソール応答による起動確認、準備中の停止、正常保存、異常時の終了待ち |
| 軽量性 | 常駐Rust合計PSS20MiB以下・待機時CPU0.1%以下、定期的な起床・記録・probeなし |
| 保守・保存 | コピー中の排他、手動停止の維持、異常終了したデータによる正常世代の置換・削除の拒否 |
| 更新・復元 | 版とワールドの切り戻し、中断後の再開、容量不足の停止前拒否、失敗版の再適用抑止 |
| 初回配置・アーカイブ | 新規保存先だけへの配置、検証後の公開、初期化の中断復旧、改変・リンク・既存データの拒否 |
| Discord | 署名・認可・本人確認・再実行拒否・読込期限・接続上限 |
| 通信設定 | 別のネットワーク名前空間での拒否と観測、UFW再読込、検証失敗時の設定維持、ログの分離 |

`tests/acceptance/support/`の模擬BDSと版取得adapterは、Cargoのexample targetとしてビルドし、本番配布物へ含めません。試験用の状態・ユーザー・systemd定義は一時領域内と確認してから使用し、後片付けします。

## 公式BDSと配布

CIは`tests/acceptance/real_bds.py`が固定する公式ZIPを取得・SHA-256照合し、通信をループバックへ分離して起動します。実行コピーと公式配布物の分離、連続再起動、停止バックアップ、識別鍵の維持、TCP終了待ちからの再起動を検証します。

合格後に静的リンクしたLinuxバイナリ・ビルド情報・実測結果・チェックサムを配布物へまとめます。検証結果は対応するGitHub Actions・Releaseを正本とし、ソースディレクトリへ履歴を蓄積しません。

CIの起動確認は、外部からのログイン・実ワールド・アドオン・各端末・実際のDiscord操作を代替しません。本番反映後の確認は[配布・設置](deployment.md)に従います。
