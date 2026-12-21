# 配布・設置

開発PCでコミット・pushし、成功したCIの成果物をSSHで転送します。本番VPSにはバイナリを設置し、ソース・Gitチェックアウト・コンパイラー・xtaskは置きません。以下のホスト名・SSH鍵・作業先は実環境へ置き換えてください。

## 配布物の準備

開発PCにはRust・Git・GitHub CLI・SSHが必要です。GitHub CLIとSSHへログイン済みの状態で実行します。

```sh
commit=$(git rev-parse HEAD)
export BDS_SSH_KEY="$HOME/.ssh/server.pem"
cargo xtask stage root@192.0.2.10 "$commit"
```

`stage`は指定コミットの成功したCI成果物を取得し、チェックサム・バイナリのコミットを照合して`/var/tmp/bdsctl-deploy-XXXXXXXX/`へ配置します。停止・設置は行いません。転送帯域は`BDS_SCP_KBIT`で変更できます。

## 新規設置

VPSはx86_64 Linux、systemd、cgroup v2、rsync 3.x、zstd、Polkit、BDSが要求するライブラリを用意します。Discordの公開HTTPS受付にはCaddyを使います。ゲーム用TCP/UDPポートと、SSH・HTTPSなど管理に必要な通信を許可してください。

VPSで設定を作ります。既存設定は上書きせず、Discordを使わない場合は`[discord]`の`enabled = false`にします。

```sh
bundle=/var/tmp/bdsctl-deploy-XXXXXXXX/bdsctl-linux-x86_64
sudo install -d -m 0755 /etc/bds
sudo install -m 0644 "$bundle/bds.toml.example" /etc/bds/config.toml
sudoedit /etc/bds/config.toml
```

開発PCから設置します。`install`は必要なユーザー・保存先・systemd定義・操作権限を準備し、サービスやタイマーを起動・有効化しません。

```sh
cargo xtask install root@192.0.2.10 /var/tmp/bdsctl-deploy-XXXXXXXX/bdsctl-linux-x86_64 "$commit"
```

VPSで`sudo bdsctl init`を実行して新規ワールドを初期化するか、[災害復元アーカイブを取り込み](../../bdsctl/docs/operations.md#必要時の手動書き出しと新規環境への復元)ます。既存データのある保存先には新規配置できません。設定と独自パックは`/var/lib/bds/data`で管理します。

```sh
sudo systemctl start bds.service
sudo bdsctl status
```

Minecraftからワールド・アドオン・権限を確認し、`sudo bdsctl backup`で停止・保存・再開まで確認します。Discordを使用する場合は[受付・通知の設定](../../bdsctl/docs/operations.md#discordの設定)を行います。確認後に自動起動とタイマーを有効にします。

```sh
sudo systemctl enable bds.service
sudo systemctl enable --now bds-daily.timer bds-update.timer
# Discordを設定した場合のみ
sudo systemctl enable --now bds-discord.service
```

## 通常の更新

Minecraft本体の定期更新とは別に、bdsctlを更新する手順です。Discordなどで案内してから実行します。

```sh
cargo xtask deploy root@192.0.2.10 /var/tmp/bdsctl-deploy-XXXXXXXX/bdsctl-linux-x86_64 "$commit"
```

停止前検証（通信設定の部分照合を含む） → ゲーム内予告と保守開始 → Discord受付・タイマーの停止 → 管理ファイル設置 → 元の稼働状態へ復帰を行います。設定・ワールド・サービスの有効化状態を変えず、元から停止中だったMinecraftも起動しません。標準の保存先・サービス名専用で、保守中は使用できません。

通常の設置エラーではバイナリ・systemd定義・ビルド情報を変更前へ戻します。正常終了後に旧管理ファイルは残しません。反映後は`bdsctl --version`・`status`、Minecraft接続とDiscord通知を確認し、不要な一時配布先を削除します。

## 失敗・切断からの再開

`sudo bdsctl status`で未完了の配布段階と実行者の生存状態を確認します。前のSSH処理が切れていても、サーバー側のインストーラーが動いていれば再開を拒否します。稼働中の処理を終了させるために配布記録を削除しないでください。

前の処理が終了した後、開発PCから同じコミットの検証済み配布物を指定して再開します。同じ本体であれば、`stage`で転送し直した配布先も指定できます。

```sh
cargo xtask resume root@192.0.2.10 /var/tmp/bdsctl-deploy-XXXXXXXX/bdsctl-linux-x86_64 "$commit"
```

再開は、記録したコミット・本体・設定・元の稼働状態・保守の所有者を検証します。設置途中なら完全停止と保守を確認して管理ファイルを再設置し、受付・タイマー・Minecraftを配布前の稼働状態へ戻します。Minecraftの復帰まで終わっている場合は再停止せず、設置ファイルと復帰状態を確認して完了します。有効化設定は変えません。

設定の変更、配布物の不一致、壊れた記録、別の保守作業では変更を進めません。再開に必要な情報を持たない記録も自動採用しません。表示された原因を確認し、必要な設定や配布物を戻して再実行します。`maintenance-end`や記録削除で途中の配布を終えたことにはできません。完了した記録と保守状態は配布module自身が片付けます。

配布形式は`BUILD.json`の`schema`と`installer_schema`で確認します。xtaskは候補バイナリ自身の`bundle-check`が返すJSONを確認し、その候補で設置・更新・再開します。ヘルプ文言による機能推定や、別のバイナリへの暗黙の切り替えは行いません。対応する形式の検証済み配布物を使用してください。

## 採用版の保管

CI成果物の保存期間は90日です。本番に採用するコミットへ`v*`タグを付けてpushし、検証済み配布物をGitHub Releaseへ残します。切り戻しもReleaseから転送・再設置します。

```sh
cargo xtask stage root@192.0.2.10 FULL_COMMIT vVERSION
```

本番の採用版は`/usr/local/share/bdsctl/BUILD.json`で確認できます。Webhookなどの秘密情報、Caddyと通信設定は別に保管してください。
