# blugit

近くのPC同士で、Bluetoothを使ってGitリポジトリを共有するCLIです。
LANやインターネットがない場所でも、 `git clone` / `git push` / `git pull` でチーム開発ができます。

## しくみ

リポジトリを公開するPCを**ホスト**、接続するPCを**ゲスト**と呼びます。

1. ホストが共有を始めると、12文字の接続コードが表示されます。
2. ゲストが接続コードで登録を申請し、ホストが `y` で読み書きを許可します。登録は初回だけです。
3. 以後は `git clone blugit://登録名` のように、普段のGitコマンドで操作できます。

登録後の通信は、互いに保存した公開鍵によるSSHで認証・暗号化されます。
SSHはアプリに組み込まれているため、アカウント作成やOSのSSHサーバー設定は不要です。

## 動作環境

- Windows（x64）、macOS（Intel / Apple Silicon）、Linux（x64、glibc 2.35以降）
- Bluetooth Classic（RFCOMM）対応アダプター（BLE専用アダプターは使えません）
- Git

Linuxは実機での動作確認がまだ済んでいません。動かなかったらすみません。

## インストール

インストールにはインターネット接続が必要です。ホストとゲストの両方のPCで実行してください。

Windows（PowerShell）:

```powershell
powershell -ExecutionPolicy Bypass -c "irm https://github.com/mujuko/blugit/releases/latest/download/blugit-installer.ps1 | iex"
```

macOS・Linux:

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/mujuko/blugit/releases/latest/download/blugit-installer.sh | sh
```

Linuxでは、実行に必要なBlueZとD-Busのライブラリも入れてください（Debian / Ubuntuの例）。

```sh
sudo apt-get update
sudo apt-get install -y bluez libdbus-1-3
```

ターミナルを開き直し、次の2つで同じバージョンが表示されればインストール完了です。
`git-remote-blugit` は、Gitが `blugit://` に接続するときに自動で呼び出すプログラムです。
更新するときも、同じインストールコマンドを実行してください。

```sh
blugit --version
git-remote-blugit --version
```

### ソースからビルドする

Rust stableと、OSごとのビルド環境を用意してください。

| OS | ビルド環境 |
|---|---|
| Windows | RustのMSVCツールチェーン、Visual Studio C++ Build Tools |
| macOS | Xcode Command Line Tools |
| Linux | BlueZ、`pkg-config`、`libdbus-1-dev`（Debian / Ubuntuの場合） |

このリポジトリのディレクトリで実行します。
コマンドが見つからない場合は、ホームディレクトリの `.cargo/bin` をPATHに追加してください。

```sh
cargo install --path . --locked --force
```

## 使い方

両PCのBluetoothを有効にしてから始めてください。
OSからBluetoothの利用許可を求められたら、許可してください。

### 1. ホストで共有を始める

共有には、作業ファイルを持たない**bareリポジトリ**を使います。同時に共有できるのは1つです。

```sh
git init --bare --initial-branch=main demo.git
blugit host ./demo.git
```

既存のプロジェクトを共有するなら、`git init` の代わりに `git clone --bare ./project demo.git` で作ってください。
元のリポジトリとは別のコピーになるため、以後の変更はpush／pullで受け渡します。

表示された接続コード（例：`00MX-8433-A77D`）またはコマンド（例：`blugit join 00MX-8433-A77D demo`）をゲストに伝え、ホストは起動したままにします。

### 2. ゲストを登録する（初回のみ）

ホストから聞いた接続コードと、このPCで使う登録名を指定します。

```sh
blugit join 00MX-8433-A77D demo
```

ゲストに `Waiting for approval` と表示されたら、ホスト側に次のような申請が届きます。

```text
! Registration requested from "GUEST-PC" [a7b83c10de42]
  Allow read/write access to "demo.git"? [y/N] (180s)
```

申請が届くと、対応するターミナルでは通知音や点滅でも知らせます。
ホストは申請した相手を確認して、許可するなら `y` を入力して Enter を押します。拒否するなら `n` または Enter だけを押します。
ゲストに `Registered with ...` と表示されたら完了です。OSがBluetoothのペアリングを求めた場合は、画面の案内に従ってください。

初回は、接続した相手の鍵を信頼して保存します。端末名は自由に設定できます。同名のPCがあるときは、ホストの申請画面とゲストの `This device` に表示された端末IDも照合できます。

登録名（ここでは `demo`）は、`blugit://demo` として使う接続先の名前です。
英数字・`-`・`_` で32文字まで、先頭は英数字にしてください。

### 3. Gitで操作する

登録名を使って、普段どおりGitを使えます。接続コードの再入力やホストの再承認は不要です。

```sh
git clone blugit://demo work
cd work
git push -u origin main   # commitした変更を送る
git pull --ff-only        # 他の人の変更を取り込む
```

ホストの画面には、ゲストごとに `fetch`（clone／pullを含む）と `push` の開始・終了が表示されます。

ホスト自身も編集するなら、`git clone ./demo.git host-work` で作業コピーを作ってください。
同じホストへの操作は1つずつ処理されます。Git操作が重なったときは、先の操作が終わるまで自動で待ちます。

## 共有を止める・再開する

ホストでCtrl+Cを押すと、実行中の転送が終わるのを待ってから停止します。すぐ止めるにはもう一度Ctrl+Cを押します。
再開するには、同じ `blugit host ./demo.git` を実行します。
WindowsとLinuxでは、前回と同じチャネルが空いていれば接続コードも変わりません。
変わった場合も、登録済みのゲストは再登録なしでそのまま使えます。

## 端末を管理する

### 自分の端末名を変える

登録申請のとき、ホスト側に表示される端末名は、デフォルトではPC名が採用されます。
変更したい場合は、申請前に `blugit device --name <新しい端末名>` を実行してください。

### 登録名の確認と削除

ゲストは、登録済みの接続先とホストの一覧を表示できます。不要になった登録名は削除でき、別のリポジトリにも使えるようになります。

```sh
blugit list
blugit forget demo
```

`forget` で消えるのは、このPCに保存した登録名とホストの鍵だけです。作業コピーはそのまま残ります。
ホスト側の許可も取り消すには、ホストで `blugit revoke` を実行してもらってください。

### Bluetoothが途切れたとき

ホストは、Bluetoothが使えなくなっても終了せずに待ち、再び使えるようになると共有を自動で再開します。
接続コードが変わった場合は新しいコードを表示します。登録済みのゲストは、そのまま同じ登録名を使えます。

### アクセス権の管理

ホストは登録済みの端末一覧を表示し、アクセスを取り消せます。
`DEVICE-ID` には、一覧に出る64桁のID、または先頭8桁以上を指定します。

```sh
blugit peers ./demo.git
blugit revoke ./demo.git <DEVICE-ID>
```

取り消した端末からの新しい接続は拒否されます。ただし、相手が取得済みの履歴は残ります。
`blugit device` で表示される保存先には秘密鍵が含まれるため、他人に渡したりGitに追加したりしないでください。

## コマンド一覧

| コマンド | 実行するPC | 内容 |
|---|---|---|
| `blugit host <bareリポジトリ> [--channel <番号>]` | ホスト | リポジトリの共有を始める。Ctrl+Cで停止 |
| `blugit join <接続コード> <登録名>` | ゲスト | ホストに端末を登録し、登録名で接続先を保存する |
| `blugit list` | ゲスト | 登録済みの登録名とホストを一覧する |
| `blugit forget <登録名>` | ゲスト | 登録名と、保存したホストの鍵をこのPCから削除する |
| `blugit peers <bareリポジトリ>` | ホスト | 登録済みの端末を一覧する |
| `blugit revoke <bareリポジトリ> <端末ID>` | ホスト | 端末のアクセス許可を取り消す |
| `blugit device [--name <端末名>]` | 両方 | この端末の名前・ID・保存先を表示する。`--name` で名前を変更 |
| `git clone blugit://<登録名>` | ゲスト | 登録したホストからcloneする。以後のpush／pullも同じ接続先を使う |

各コマンドの詳しい使い方は、`blugit <コマンド> --help` で確認できます。
鍵と登録情報の保存先は、環境変数 `BLUGIT_HOME` で変更できます。
`blugit --state-dir` でも指定できますが、Gitから呼ばれる `git-remote-blugit` には伝わりません。ゲストでは `BLUGIT_HOME` にも同じ保存先を指定してください。

## 困ったとき

### 接続できない

ホストで `blugit host` が起動中か、両PCのBluetoothが有効かを確認してください。
macOSでは、初回や更新後にBluetoothの利用許可を求められることがあります。

### 登録が拒否された・承認の期限が切れた

ホストが180秒以内に承認しないと申請は失効します。再申請には同じ `blugit join` を実行します。
同時に申請できるのは1台です。前の申請が時間切れや切断で終了し、ホストに `Press Enter to show the new request` と出たら、Enter で次の申請を表示してください。
拒否や取り消しの直後は、Bluetooth接続が一時的に失敗することがあります。`blugit join` は自動で1回だけ再試行します。それでも失敗したら、少し待って同じ接続コードで実行し直してください。

### 別のPCからも使いたい

PCごとに `blugit join` で登録してください。同じ登録名にすれば、同じ `blugit://demo` を使えます。

### ホストが別のリポジトリを共有し始めた

登録名は登録時のリポジトリと結び付いています。新しいリポジトリには、別の登録名で `join` してください。
同じ登録名を使い続けたいときは、`blugit forget <登録名>` で前の登録を削除してから `join` してください。

### `host key changed` と表示される

ホストの鍵が、登録したときと変わっています。OSの入れ直しなどで鍵が作り直されたのか、必ずホスト本人に確かめてください。
心当たりがあれば、表示された `blugit forget <登録名>` を実行してから `join` し直します。心当たりがなければ、別の端末につながろうとしている可能性があるので中止してください。

### チャネルを指定したい

チャネル（Bluetooth上の接続口の番号）は自動で選ばれます。
`blugit host ./demo.git --channel 8` のように1〜30で固定することもでき、使用中ならエラーで終了します。

## 開発に参加する方へ

- [設計](docs/architecture.md)：認証方式、処理の流れ、モジュール構成
- [チャネル自動解決](docs/channel-resolution.md)：ホスト再起動後の再接続のしくみ
- [検証記録](docs/validation.md)：自動テストと実機での確認範囲
- [リリース手順](docs/releasing.md)：配布設定と公開手順
- [依存関係とセキュリティ検査](docs/security-maintenance.md)：検査・更新・ライセンス一覧の再生成

自動テストは `cargo test --locked --features test-transport` で実行します。
`test-transport` はBluetoothをIP接続で代替するテスト専用機能のため、通常のビルドでは有効にしないでください。

## セキュリティ

機密情報・高い保証を必要とする業務用途は対象外です。
脆弱性の報告方法と保護の範囲は[セキュリティ方針](SECURITY.md)を参照してください。

## ライセンス

[Apache License 2.0](LICENSE)で公開しています。
依存ライブラリのライセンス・著作権表示は[第三者ライセンス一覧](THIRD_PARTY_LICENSES.html)に記載しています。
