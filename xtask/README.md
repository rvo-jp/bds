# xtask

開発PC・CI用ツールの唯一の入口です。検査・試験・包装・転送をRustで実行します。サーバー上の停止・設置・明示的な再開・復旧は、配布物に含まれるbdsctlの短命な操作が担当します。

## 開発

Rust 1.96以上が必要です。Pythonの環境は不要です。

```sh
cargo xtask check
```

整形、workspace全体のClippy・Rust試験、試験用実行ファイルのビルドをまとめます。`bdsctl/`の本番用依存はxtaskに依存しません。

## Discordコマンド登録

開発PCに置いた公開管理設定を使います。登録内容はbdsctlの操作一覧と共有し、対象Discordサーバーのコマンド一覧を`restart`と`reboot`へ置き換えます。Bot Tokenは登録時だけ標準入力から読み、保存しません。シェル履歴へTokenを書かないでください。

```bash
read -r -s -p 'Bot Token: ' BDS_REGISTER_TOKEN; printf '\n'
printf '%s' "$BDS_REGISTER_TOKEN" | cargo xtask register-commands ./bds.toml
unset BDS_REGISTER_TOKEN
```

## 配布

Git・認証済みGitHub CLI・SSHを使用します。ホスト名とSSH鍵は実環境へ置き換えます。

```sh
export BDS_SSH_KEY="$HOME/.ssh/server.pem"
cargo xtask stage root@192.0.2.10 HEAD
```

成功したCI成果物を取得・チェックサム照合し、VPSの一時領域へ転送・再検証します。`stage`はサービスと設定を変更しません。表示された配布先と完全なコミットIDを使い、停止の案内後に反映します。

```sh
cargo xtask deploy root@192.0.2.10 /var/tmp/bdsctl-deploy-XXXXXXXX/bdsctl-linux-x86_64 COMMIT
```

事前転送を分けない通常更新は`cargo xtask deploy HOST [COMMIT]`で取得から実行できます。`deploy`は停止前検証・ゲーム内予告・保守・設置・元の稼働状態への復帰を行います。既存の設定・ワールド・有効化状態を変えず、手動停止中のMinecraftは起動しません。

中断した配布は`cargo xtask resume HOST BUNDLE_DIR COMMIT`で記録を検証して再開します。

新規設置と、配布記録のない完全停止状態での再設置は別の操作です。VPSに必要なOSソフトウェアと`/etc/bds/config.toml`を先に用意し、完全停止状態で実行します。

```sh
cargo xtask install HOST BUNDLE_DIR COMMIT
```

`install`はサービスやタイマーの起動・有効化を行いません。初期化、Discordと通信設定、起動確認は[サーバー運用手順](../bdsctl/docs/operations.md)へ進みます。

## CI・試験・包装

```sh
cargo xtask check
# 以下はrootの使い捨てLinux環境だけで実行
sudo target/debug/xtask test-linux BDSCTL target/debug/examples
sudo target/debug/xtask test-bds BDSCTL
# Linux用本体を、BDS_COMMIT=完全なHEADを指定してビルドした後
cargo xtask package
```

`test-linux`は模擬BDS・一時ユーザー・一時systemd定義・独立ネットワークで受入試験を行います。ホストの本番サービスを使用せず、ネットワーク試験はホスト名前空間での実行を拒否します。`test-bds`は固定した公式ZIPを取得・SHA-256照合し、実BDSを隔離して試験します。ZIPを用意済みなら最後にそのパスを渡せます。

`package [OUTPUT_DIR [BINARY]]`はクリーンなHEADとバイナリのコミット一致を要求します。既定の本体は`target/x86_64-unknown-linux-musl/release/bdsctl`、出力先は空の`dist/`です。配布物に開発ツール・試験・ソースを含めません。必要なシステムソフトウェアと確認内容は[検証](docs/testing.md)、更新失敗時の再開は[配布](docs/deployment.md)を参照してください。

## moduleの責務

- `distribution`はコミットに結合した配布物・転送・明示的な反映を担当します。配布形式はbdsctlの`bundle`と共有します。
- `acceptance`は操作のinterfaceから結果を検証します。模擬BDSと実BDSは実際のadapterで、配置物の文字列を別の実装へ複製しません。試験用adapterの内部呼出しと起動条件もこのmoduleが扱い、CLIには公開タスクの選択だけを置きます。
- `command`はローカルの外部コマンドと一時領域を担当します。子の終了と標準出力・標準エラーの読み終わりを同じ期限で待ち、期限超過・中断・読込失敗ではそのコマンド専用のプロセス群を終了して直接の子を回収します。ローカルコマンドの標準入力は既定で閉じ、必要な入力ファイルだけ明示します。通常のxtask実行ではSIGINT・SIGTERM・SIGHUPで中断し、後片付け用コマンドは中断後も期限付きで実行します。試験用adapterは元のシグナル処理を使います。汎用ワークフローや常駐処理を作りません。
