# 検証

試験は、管理操作のinterfaceから観測できる結果と、データを守る条件を検証します。配布は停止前・設置中・受付復帰・Minecraft復帰の中断からの明示的な再開と、設定・配布物・保守の不一致で変更しないことを検証します。

内部の呼出順だけを固定する試験や、完了した単発作業の試験は置きません。

## 開発PC

Rust 1.96以上で`cargo xtask check`を実行します。整形・Clippy・workspaceの試験・試験用adapterのビルドを同じ入口から行い、Pythonやローカル用シェルツールは使いません。

## Linuxの隔離試験

root、systemd、cgroup v2、rsync、zstd、iproute2、nftables、UFW、rsyslog、OpenSSL、curlが必要です。使い捨てのCI環境で実行してください。

```sh
cargo xtask check
sudo target/debug/xtask test-linux target/x86_64-unknown-linux-musl/release/bdsctl target/debug/examples
sudo target/debug/xtask test-bds target/x86_64-unknown-linux-musl/release/bdsctl
```

監督の準備・起動・正常停止、待機中のPSS/CPUと定期起床の不在、保守・排他・バックアップ、更新失敗の巻き戻し、失敗版の抑止、中断復旧、初回配置、災害復元アーカイブ、Discordの認可と受付制限を検証します。IPBAN・IP履歴・UFW再読込・rsyslogの試験もRustの同じ入口から実行します。通信設定チェックは実際のnftablesの出力を照合し、規則を変更しないことと、不正なUDP対応付けを拒否することを独立ネットワーク内で検証します。

`xtask/examples/`の模擬BDSと版取得adapterは試験専用です。生成物はworkspaceの`target/debug/examples/`へ置き、本番へ配布しません。

## 公式BDSと配布

CIは`xtask/src/acceptance/real.rs`が固定する公式ZIPを取得・SHA-256照合し、通信をループバックへ分離して起動します。実行コピーと公式配布物の分離、連続再起動、停止バックアップ、識別鍵の維持、TCP終了待ちからの再起動を検証します。

合格後に静的リンクしたLinuxバイナリ・ビルド情報・実測結果・チェックサムを配布物へまとめます。検証結果は対応するGitHub Actions・Releaseを正本とし、ソースディレクトリへ履歴を蓄積しません。

CIの起動確認は、外部からのログイン・実ワールド・アドオン・各端末・実際のDiscord操作を代替しません。本番反映後の確認は[配布・設置](deployment.md)に従います。
