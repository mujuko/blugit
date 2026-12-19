# Changelog

## Unreleased

- `blugit join` がBluetooth接続に失敗したとき、自動で1回だけ再試行するようにしました。
- ホストの新しいチャネルを保存できなくても、認証済みの接続を破棄せずにGit操作を続けるようにしました。
- 端末の登録記録が1件壊れていても、`blugit peers` と `blugit revoke` でほかの端末を管理できるようにしました。壊れた記録も `blugit revoke` で削除できます。
- `blugit host` に通常のリポジトリや存在しない場所を指定したとき、原因に合った対処を表示するようにしました。Git自体のエラーも表示します。
- `blugit --state-dir` を付けて `join` したとき、`git clone` に必要な `BLUGIT_HOME` の設定も表示するようにしました。
- 移動したリポジトリでも、共有を再開する前に `blugit peers` と `blugit revoke` を使えるようにしました。

## 1.0.3 - 2026-12-14

- ゲストが接続コードで登録を申請し、ホストが `y` でリポジトリへの読み書きを許可できるようにしました。ホストは `n` または Enter で拒否できます。
- 登録時の6桁の確認番号を廃止しました。初回は申請した相手を対面で確認してから承認してください。登録後のGit通信は保存した公開鍵を使ってSSHで認証・暗号化します。
- WindowsとmacOSを入れ替え、Bluetooth経由の登録・拒否・clone・push・pullを確認しました。
- Rustの依存関係を更新し、同梱するライセンス一覧を更新しました。
- Gitとblugitの使い方をまとめた[オンラインガイド](https://mujuko.github.io/blugit/)を公開しました。

## 1.0.2 - 2026-11-12

- `blugit host` の表示を整理し、接続コードとリポジトリ名を使った `blugit join` のコマンド例を表示します。
- 登録申請、6桁の確認番号、登録後の `git clone` の案内を読みやすくしました。
- 通常のRust CIをPR・`main` へのpush・手動実行に絞り、配布ビルドをリリース前チェックとタグ公開に集約しました。

## 1.0.1 - 2026-11-10

- 依存関係を更新しました（rand 0.10、x25519-dalek 3、dirs 7、uuid 1.29.1、cc 1.11.1）。
- randの新APIに対応し、鍵・確認番号・nonceには引き続きOSの暗号学的乱数を使います。
- リリース用のcheckoutをv7のコミットへ固定し、cargo-distから再生成できる設定にしました。

## 1.0.0 - 2026-11-10

初回の安定版リリースです。

- Bluetooth Classic（RFCOMM）経由で、1つのbare Gitリポジトリを共有できます。
- 6桁の確認番号で端末を登録し、以後はSSHの公開鍵認証と暗号化でGitを転送します。
- `blugit://登録名` を使い、通常のGitでclone・push・pullできます。
- ホスト再起動でチャネルが変わった場合も、認証して接続先を更新します。
- Windows x64、macOS Intel / Apple Silicon、Linux x64の配布物とインストーラーを提供します。

Linuxの実Bluetooth検証は未実施です。OSごとの確認範囲と既知の制約は
[検証記録](docs/validation.md)と[セキュリティ方針](SECURITY.md)を参照してください。
